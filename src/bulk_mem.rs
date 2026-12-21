//! The bulk import of a PBF file in memory (`import_pbf`), used instead of
//! the `Loader` when the memory budget holds the node positions of the file
//! and a good part of its records (`fits`). It needs a file sorted by type
//! and id, as `osmium sort` writes it (the planet and the extracts are), and
//! node ids below `MAX_NODE_ID`: a file whose header does not say it is
//! sorted goes to the `Loader`, and so does one that turns out to be
//! unsorted after all (`take_fallback`).
//!
//! All threads decode blocks, each taking the next one (`Pass`). A worker
//! makes the records of a block as the `Loader` makes them and keeps them in
//! memory, ordered by bucket: a range of keys of a table. The node positions
//! go to a compact store (`NodeStore`, about 7 bytes per node), which the
//! ways and relations read instead of a lookup file. The id indexes, the
//! store and the user names come in file order, which a thread of the pass
//! follows (`Ordered`). Once the blocks of a kind are read, its buckets are
//! sorted and packed into chunks by all threads, a stretch of buckets each,
//! and the chunks go to the writing thread in key order while the next kind
//! is read (`encode_pass`). Records beyond the budget are left for another
//! pass over the blocks of the kind, from the bucket where this one stopped
//! (`PassStore::insert`).

use super::*;
use crate::store::codec::ID_BUCKET_BITS;
use crate::update::areas::{self, AreaReport, AreaWay};
use osmpbf::{BlobDecode, BlobReader, Element, PrimitiveBlock};
use rayon::prelude::*;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, Instant};

/// The memory budget below which the spill path is used whatever the file.
pub const MIN_MEMORY: usize = 4096 << 20;
/// The budget has to be this many times the size of the file at least.
const FILE_FACTOR: usize = 2;

/// Whether `import_pbf` takes this import (else the `Loader` does): the
/// budget holds the memory besides the passes (`reserve`) and twice the file.
pub fn fits(path: &Path, opts: &BulkOptions) -> bool {
    let Ok(len) = std::fs::metadata(path).map(|m| m.len() as usize) else { return false };
    !opts.attic && path.to_string_lossy().ends_with(".pbf") && opts.memory >= MIN_MEMORY.max(reserve(threads(), opts.memory).saturating_add(FILE_FACTOR.saturating_mul(len))) && sorted_header(path)
}

/// Whether the header of the PBF file says it is sorted by type and id.
fn sorted_header(path: &Path) -> bool {
    let Ok(mut r) = BlobReader::from_path(path) else { return false };
    matches!(r.next().map(|b| b.map_err(anyhow::Error::from).and_then(|b| pbf::decode_blob(&b, |_| Ok(())))), Some(Ok(pbf::Decoded::Header(h))) if h.sorted)
}

fn threads() -> usize {
    std::thread::available_parallelism().map_or(4, |n| n.get())
}

/// Memory taken besides the records of the passes and the node store: the
/// bucket tables, the buffers of the reading threads, and those of the
/// packing threads (`pack_threads`).
fn reserve(threads: usize, memory: usize) -> usize {
    (3 << 30) + threads * (32 << 20) + pack_threads(threads, memory) * PACK_BYTES
}

/// Memory of a packing thread: its scratch buffers (`Scratch`) and its
/// share of the chunks waiting for the writer (`Ordered`, `Spare`).
const PACK_BYTES: usize = 192 << 20;

/// Packing threads: all, while their memory takes a quarter of the budget
/// at most (Germany at --memory 24576 took 36 GB with 96 of them).
fn pack_threads(threads: usize, memory: usize) -> usize {
    (memory / 4 / PACK_BYTES).clamp(threads.min(4), threads)
}

/// The budget the passes plan with: `memory`, but no more than the memory
/// available now (`MemAvailable`) less a tenth of the physical memory for
/// the page cache (the database pages written, the blobs read).
fn budget(memory: usize, phys: usize) -> usize {
    let avail = std::fs::read_to_string("/proc/meminfo").ok().and_then(|s| {
        let l = s.lines().find(|l| l.starts_with("MemAvailable:"))?;
        l.split_whitespace().nth(1)?.parse::<usize>().ok().map(|kb| kb << 10)
    });
    let Some(avail) = avail else { return memory };
    let cap = avail.saturating_sub(phys / 10).max(MIN_MEMORY);
    if cap < memory {
        crate::say!("import: planning with {} MiB, the memory available less a tenth of the memory", cap >> 20);
    }
    memory.min(cap)
}

/// Buckets per table: a bucket is a range of keys (`data_bucket`,
/// `tag_bucket`, `member_bucket`), and a pass and a stretch are ranges of
/// buckets. The global bucket of a record is `table << NB_BITS | bucket`.
const NB_BITS: u32 = 22;
const T_DATA: u32 = 0;
const T_TAGS: u32 = 1;
const T_MEMBERS: u32 = 2;
const BUCKETS: u32 = 3 << NB_BITS;
/// Record bytes a worker sorts and packs at once: every stretch ends with
/// a chunk that is not full, as those of `write_chunks_par`. (8 MiB made
/// the planet's node tables pack-bound: writer 0.5 busy instead of 0.95.)
const STRETCH: usize = 32 << 20;
/// A bucket larger than this is sorted and packed by all threads.
const BIG: usize = 4 * STRETCH;
/// Bytes appended between the commits of the writing thread: LMDB holds
/// 131071 dirty pages (512 MiB) in a transaction and writes some of them
/// out early beyond that, sorting the list of those each time (planet,
/// 1 GiB: node tables 237 s, 448 MiB: 222 s, 256 MiB: no faster).
const COMMIT_BYTES: usize = 448 << 20;
/// Node ids below this only (the store's directory is that large, untouched
/// pages taking no memory).
const MAX_NODE_ID: u64 = 1 << 40;

/// The first 16 bytes of a key as an integer that sorts as they do (zeros
/// behind a shorter key).
fn be16(k: &[u8]) -> u128 {
    let mut b = [0u8; 16];
    let n = k.len().min(16);
    b[..n].copy_from_slice(&k[..n]);
    u128::from_be_bytes(b)
}

/// The first 32 bytes of a tag record without its id (as `be16` makes
/// them): the records of one entry (key, value and cell) share a bucket.
fn tag_key(k: &[u8]) -> (u128, u128) {
    let g = &k[..k.len() - 8];
    (be16(g), be16(g.get(16..).unwrap_or(&[])))
}

/// Buckets of the data and tag records of a kind: the keys of a sample of
/// its records, at equal distances (`Ctx::sample`). With buckets by fixed
/// key bits, a bucket held all addr:* tags of the planet's nodes, tens of
/// GB, sorted and packed by one thread with three times its size beside.
#[derive(Default)]
struct Splits {
    data: Vec<u128>,
    tags: Vec<(u128, u128)>,
}

/// Buckets per table at most.
const SPLITS: usize = 1 << 16;

impl Splits {
    /// The bucket of a chunk key (13 bytes).
    fn data(&self, k: &[u8]) -> u32 {
        let v = be16(k);
        self.data.partition_point(|&b| b <= v) as u32
    }

    fn tags(&self, k: &[u8]) -> u32 {
        let v = tag_key(k);
        self.tags.partition_point(|b| *b <= v) as u32
    }

    /// Boundaries at equal distances in sorted samples.
    fn bounds<T: Ord + Copy>(mut v: Vec<T>) -> Vec<T> {
        v.sort_unstable();
        let n = (v.len() / 8).min(SPLITS - 1);
        let mut b: Vec<T> = (1..=n).map(|i| v[i * v.len() / (n + 1)]).collect();
        b.dedup();
        b
    }
}
/// The bucket of a member record `mtype(1) id>>8 (8) low(1) rel(8)`.
fn member_bucket(k: &[u8]) -> u32 {
    let hi = u64::from_be_bytes(k[1..9].try_into().expect("member record")) >> 6;
    (k[0] as u32 & 3) << 20 | hi.min(0xfffff) as u32
}

/// A record of a stretch by its number (`encode_pass`).
type Get<'g, 'a> = &'g (dyn Fn(usize) -> (&'a [u8], &'a [u8]) + Sync);

/// The order of the records `0..n` of table `t` by key, into `order`: the
/// key of each as an integer that sorts as the key does (two u64), then
/// the record's number. A chunk key is 13 bytes; a member record is mtype
/// (2 bits), member id and relation id (63 bits each); a tag record is the
/// rank of its prefix (key and value) among those of the records, its cell
/// and its id. (Slices of the records in that order took 32 bytes a record
/// more: planet, 150 MB per packing thread in all.)
fn sort_recs<'a>(t: u32, n: usize, get: Get<'_, 'a>, par: bool, order: &mut Vec<(u64, u64, u32)>) {
    fn be(b: &[u8]) -> u128 {
        b.iter().fold(0u128, |a, &x| a << 8 | x as u128)
    }
    let split = |k: u128, i: usize| ((k >> 64) as u64, k as u64, i as u32);
    order.clear();
    // Member ids of 63 bits (a negative one is above; its top bit is that
    // of byte 2): else a plain sort.
    let plain = |order: &mut Vec<(u64, u64, u32)>| {
        order.clear();
        order.extend((0..n).map(|i| (0, 0, i as u32)));
        let cmp = |a: &(u64, u64, u32), b: &(u64, u64, u32)| get(a.2 as usize).0.cmp(get(b.2 as usize).0);
        if par { order.par_sort_unstable_by(cmp) } else { order.sort_unstable_by(cmp) }
    };
    match t {
        T_MEMBERS if (0..n).any(|i| get(i).0[2] & 0x80 != 0) => return plain(order),
        T_DATA | T_MEMBERS => {
            let key = |i: usize| {
                let k = get(i).0;
                if t == T_DATA {
                    split(be(k) << 24, i)
                } else {
                    let mid = be(&k[1..10]) as u64 & (u64::MAX >> 1);
                    split(((k[0] & 3) as u128) << 126 | (mid as u128) << 63 | be(&k[10..18]) & (u64::MAX >> 1) as u128, i)
                }
            };
            if par { order.par_extend((0..n).into_par_iter().map(key)) } else { order.extend((0..n).map(key)) }
        }
        _ => {
            // Ranks of the distinct prefixes (24 bits; else a plain sort).
            fn prefix(k: &[u8]) -> &[u8] {
                &k[..k.len() - 13]
            }
            let mut distinct: Vec<&[u8]> = if par {
                let sets: Vec<rustc_hash::FxHashSet<&[u8]>> = (0..n.div_ceil(1 << 20)).into_par_iter().map(|c| (c << 20..((c + 1) << 20).min(n)).map(|i| prefix(get(i).0)).collect()).collect();
                let mut all = rustc_hash::FxHashSet::default();
                sets.into_iter().for_each(|s| all.extend(s));
                all.into_iter().collect()
            } else {
                let set: rustc_hash::FxHashSet<&[u8]> = (0..n).map(|i| prefix(get(i).0)).collect();
                set.into_iter().collect()
            };
            if distinct.len() >= 1 << 24 {
                return plain(order);
            }
            distinct.sort_unstable();
            let rank: rustc_hash::FxHashMap<&[u8], u32> = distinct.iter().enumerate().map(|(i, p)| (*p, i as u32)).collect();
            let key = |i: usize| {
                let k = get(i).0;
                split((rank[prefix(k)] as u128) << 104 | be(&k[k.len() - 13..]), i)
            };
            if par { order.par_extend((0..n).into_par_iter().map(key)) } else { order.extend((0..n).map(key)) }
        }
    }
    if par {
        order.par_sort_unstable_by_key(|k| (k.0, k.1));
    } else {
        order.sort_unstable_by_key(|k| (k.0, k.1));
    }
}

/// `f()`, with a panic as an error: a thread that panicked would leave the
/// thread in file order (`Ordered`) waiting for its item.
fn caught<T>(f: impl FnOnce() -> Result<T>) -> Result<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or_else(|_| Err(anyhow::anyhow!("a thread of the import panicked")))
}

/// Set when the file cannot be imported in memory (`take_fallback`).
static FALLBACK: AtomicBool = AtomicBool::new(false);

/// Whether `import_pbf` failed because the file is not sorted or has node
/// ids the node store does not take: the caller imports it again with the
/// `Loader`, into the emptied database. Resets the flag, and the allocator
/// gives freed memory back as usual again (`Allocator::keep`).
pub fn take_fallback() -> bool {
    let f = FALLBACK.swap(false, Relaxed);
    if let (true, Some(a)) = (f, allocator()) {
        (a.quick)(false);
    }
    f
}

fn unsorted(what: &str) -> anyhow::Error {
    FALLBACK.store(true, Relaxed);
    anyhow::anyhow!("{what}: the in-memory import needs a file sorted by type and id")
}

// ---------------------------------------------------------------------------
// Memory.

/// An anonymous mapping whose pages take memory once written to; with
/// `huge` on huge pages where the system gives them (`madvise`). Not for
/// the slabs (`Slabs`): a fault on such a page compacts memory when it is
/// full (planet: 271k compaction stalls and 190M pages scanned by direct
/// reclaim, the reading threads in `page_lock_anon_vma_read`).
struct Mapping {
    ptr: *mut u8,
    len: usize,
}

// SAFETY: the mapping is plain memory owned by this value; the users below
// write to disjoint parts of it, or through atomics.
unsafe impl Send for Mapping {}
unsafe impl Sync for Mapping {}

impl Mapping {
    fn new(len: usize, huge: bool) -> Result<Mapping> {
        // SAFETY: a new private anonymous mapping, aliased by nothing.
        let p = unsafe { libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE, -1, 0) };
        if p == libc::MAP_FAILED {
            bail!("reserving {} MiB of address space failed: {}", len >> 20, std::io::Error::last_os_error());
        }
        if huge {
            // SAFETY: the range is the mapping just made. A failure only means no huge pages.
            unsafe { libc::madvise(p, len, libc::MADV_HUGEPAGE) };
        }
        Ok(Mapping { ptr: p as *mut u8, len })
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: the mapping made in `new`, used by nothing any more.
        unsafe { libc::munmap(self.ptr as *mut libc::c_void, self.len) };
    }
}

/// Bytes of a slab of block records (`Slabs`), and of the region of one
/// that a worker fills at a time.
const SLAB: usize = 1 << 30;
/// Bytes given back at a time at the end (`import_pbf`).
const PIECE: usize = 256 << 20;
const REGION: usize = 64 << 20;

/// Memory for the records of the blocks of the passes (`Recs::finish`):
/// mappings of our own (slabs), of which each worker takes a region at a
/// time and fills it block after block. The records of a block came from
/// the allocator before, up to tens of MiB at once: mimalloc took most of
/// them from the system (its arena chunks fragmented), and each mmap and
/// munmap waited for the page faults of all threads, which then waited for
/// it (planet: 120-157 threads in page faults for two minutes). The slabs
/// of a packed pass come back here: for later passes with `keep` (their
/// pages stay), else to the system.
struct Slabs {
    free: Mutex<Vec<Mapping>>,
    keep: bool,
}

impl Drop for Slabs {
    fn drop(&mut self) {
        // Kept slabs go with the process, as the memory the allocator keeps.
        if self.keep {
            std::mem::forget(std::mem::take(self.free.get_mut().unwrap_or_else(|e| e.into_inner())));
        }
    }
}

/// The slabs of a pass, and the bytes used of the last one.
struct PassMem {
    slabs: Arc<Slabs>,
    st: Mutex<(Vec<Mapping>, usize)>,
}

impl PassMem {
    fn new(slabs: &Arc<Slabs>) -> PassMem {
        PassMem { slabs: slabs.clone(), st: Mutex::new((Vec::new(), 0)) }
    }

    /// A region of `min` bytes at least: its start and length.
    fn region(&self, min: usize) -> Result<(usize, usize)> {
        let len = min.max(REGION).next_multiple_of(2 << 20);
        let mut st = self.st.lock().unwrap_or_else(|e| e.into_inner());
        if !st.0.last().is_some_and(|m| m.len - st.1 >= len) {
            let kept = if len <= SLAB { self.slabs.free.lock().unwrap_or_else(|e| e.into_inner()).pop() } else { None };
            let m = match kept {
                Some(m) => m,
                None => Mapping::new(len.max(SLAB), false)?,
            };
            st.0.push(m);
            st.1 = 0;
        }
        let at = st.1;
        st.1 += len;
        Ok((st.0.last().expect("a slab").ptr as usize + at, len))
    }
}

impl Drop for PassMem {
    fn drop(&mut self) {
        let mine = std::mem::take(&mut self.st.get_mut().unwrap_or_else(|e| e.into_inner()).0);
        if self.slabs.keep {
            let mut free = self.slabs.free.lock().unwrap_or_else(|e| e.into_inner());
            free.extend(mine.into_iter().filter(|m| m.len == SLAB));
        }
    }
}

/// Writes to memory of a slab region (`Recs::finish`), within `buf`.
struct Cursor<'a> {
    buf: &'a mut [u8],
    n: usize,
}

impl Cursor<'_> {
    fn put(&mut self, b: &[u8]) {
        self.buf[self.n..self.n + b.len()].copy_from_slice(b);
        self.n += b.len();
    }

    fn uv(&mut self, mut v: u64) {
        while v >= 0x80 {
            self.buf[self.n] = v as u8 | 0x80;
            self.n += 1;
            v >>= 7;
        }
        self.buf[self.n] = v as u8;
        self.n += 1;
    }
}

// ---------------------------------------------------------------------------
// Node positions by id.

/// Node positions in groups of 256 ids: a directory entry per group (its
/// place in the arena, 0 for none), and in the arena per group a presence
/// bitmap, the lower corner of its positions and the bits of their offsets
/// from it, then the offsets of its nodes bit-packed in id order.
struct NodeStore {
    dir: Mapping,
    arena: Mapping,
    used: AtomicUsize,
}

const GROUP_HEADER: usize = 42;

fn bits(x: u32) -> u32 {
    32 - x.leading_zeros()
}

impl NodeStore {
    fn new(arena: usize) -> Result<NodeStore> {
        Ok(NodeStore { dir: Mapping::new((MAX_NODE_ID >> 8) as usize * 8, true)?, arena: Mapping::new(arena + 64, true)?, used: AtomicUsize::new(64) })
    }

    fn dir(&self) -> &[AtomicU64] {
        // SAFETY: the mapping is `len` bytes, zeroed, aligned to a page; AtomicU64 has the layout of u64.
        unsafe { std::slice::from_raw_parts(self.dir.ptr as *const AtomicU64, self.dir.len / 8) }
    }

    /// Append the group of `nodes` (sorted, one group) to `out`.
    fn encode_group(nodes: &[(Id, Pt)], out: &mut Vec<u8>) {
        let (mut y0, mut y1, mut x0, mut x1) = (u32::MAX, 0, u32::MAX, 0);
        let mut bm = [0u64; 4];
        for &(id, p) in nodes {
            (y0, y1, x0, x1) = (y0.min(p.y), y1.max(p.y), x0.min(p.x), x1.max(p.x));
            let s = (id & 255) as usize;
            bm[s >> 6] |= 1 << (s & 63);
        }
        let (wy, wx) = (bits(y1 - y0), bits(x1 - x0));
        for w in bm {
            out.extend_from_slice(&w.to_le_bytes());
        }
        out.extend_from_slice(&y0.to_le_bytes());
        out.extend_from_slice(&x0.to_le_bytes());
        out.extend_from_slice(&[wy as u8, wx as u8]);
        let at = out.len();
        let wt = (wy + wx) as usize;
        let bytes = (nodes.len() * wt).div_ceil(8);
        out.resize(at + bytes + 16, 0);
        for (i, &(_, p)) in nodes.iter().enumerate() {
            let v = ((p.y - y0) as u128 | ((p.x - x0) as u128) << wy) << (i * wt & 7);
            let o = at + (i * wt >> 3);
            let old = u128::from_le_bytes(out[o..o + 16].try_into().expect("16 bytes"));
            out[o..o + 16].copy_from_slice(&(old | v).to_le_bytes());
        }
        out.truncate(at + bytes);
    }

    /// Copy encoded groups to the arena; `at` holds each group and where it
    /// starts in `out`.
    fn place(&self, out: &[u8], at: &[(u64, usize)]) -> Result<()> {
        let base = self.used.fetch_add(out.len(), Relaxed);
        if base + out.len() + 16 > self.arena.len {
            bail!("the node store is full ({} MiB)", self.arena.len >> 20);
        }
        // SAFETY: the range was handed to this call alone by `used`, inside the mapping.
        unsafe { std::ptr::copy_nonoverlapping(out.as_ptr(), self.arena.ptr.add(base), out.len()) };
        let dir = self.dir();
        for &(g, rel) in at {
            dir[g as usize].store((base + rel) as u64, Relaxed);
        }
        Ok(())
    }

    /// Encode and place the groups of `nodes` (sorted, whole groups).
    fn put_groups(&self, nodes: &[(Id, Pt)], out: &mut Vec<u8>, at: &mut Vec<(u64, usize)>) -> Result<()> {
        out.clear();
        at.clear();
        for g in nodes.chunk_by(|a, b| a.0 >> 8 == b.0 >> 8) {
            at.push((g[0].0 >> 8, out.len()));
            Self::encode_group(g, out);
        }
        if at.is_empty() { Ok(()) } else { self.place(out, at) }
    }

    fn bytes(&self) -> usize {
        self.used.load(Relaxed)
    }

    #[inline]
    fn get(&self, id: Id) -> Option<Pt> {
        let off = self.dir().get((id >> 8) as usize)?.load(Relaxed) as usize;
        if off == 0 {
            return None;
        }
        // SAFETY: `off` is the start of a group placed in the arena, which
        // has 16 bytes beyond the last group for the reads below.
        unsafe {
            let h = self.arena.ptr.add(off);
            let s = (id & 255) as usize;
            let (w, b) = (s >> 6, s & 63);
            let word = |i: usize| std::ptr::read_unaligned(h.add(i * 8) as *const u64);
            let bw = word(w);
            if bw >> b & 1 == 0 {
                return None;
            }
            let mut rank = (bw & ((1u64 << b) - 1)).count_ones() as usize;
            for i in 0..w {
                rank += word(i).count_ones() as usize;
            }
            let y0 = std::ptr::read_unaligned(h.add(32) as *const u32);
            let x0 = std::ptr::read_unaligned(h.add(36) as *const u32);
            let (wy, wx) = (*h.add(40) as u32, *h.add(41) as u32);
            let bit = rank * (wy + wx) as usize;
            let v = std::ptr::read_unaligned(h.add(GROUP_HEADER + (bit >> 3)) as *const u128) >> (bit & 7);
            let dy = (v as u64 & ((1u64 << wy) - 1)) as u32;
            let dx = ((v >> wy) as u64 & ((1u64 << wx) - 1)) as u32;
            Some(Pt { y: y0 + dy, x: x0 + dx })
        }
    }
}

/// Bounding box, C++ index and completeness of the ways that are members of
/// relations, by id.
#[derive(Default)]
struct Boxes(Vec<(Id, Rect, u32, bool)>);

impl Boxes {
    fn get(&self, id: Id) -> Option<(Rect, u32, bool)> {
        let i = self.0.binary_search_by_key(&id, |b| b.0).ok()?;
        let b = &self.0[i];
        Some((b.1, b.2, b.3))
    }
}

/// A set of ids: a bitmap below `MAX_NODE_ID`, the ids above (a member id
/// may be anything, a negative one too) sorted apart.
#[derive(Default)]
struct IdSet(Vec<u64>, Vec<u64>);

impl IdSet {
    fn new(ids: impl Iterator<Item = Id> + Clone) -> IdSet {
        let max = ids.clone().filter(|&id| id < MAX_NODE_ID).max().unwrap_or(0);
        let mut set = vec![0u64; (max >> 6) as usize + 1];
        let mut big = Vec::new();
        for id in ids {
            if id < MAX_NODE_ID {
                set[(id >> 6) as usize] |= 1 << (id & 63);
            } else {
                big.push(id);
            }
        }
        big.sort_unstable();
        big.dedup();
        IdSet(set, big)
    }

    fn contains(&self, id: Id) -> bool {
        if id < MAX_NODE_ID {
            self.0.get((id >> 6) as usize).is_some_and(|w| w >> (id & 63) & 1 != 0)
        } else {
            self.1.binary_search(&id).is_ok()
        }
    }
}

// ---------------------------------------------------------------------------
// The blobs of the file.

/// The data blobs of the mapped file, found by a thread of their own while
/// the first ones are decoded.
struct Blobs<'m> {
    map: &'m [u8],
    file: &'m File,
    st: Mutex<(Vec<(usize, usize)>, bool)>,
    cv: Condvar,
    /// The file opened with `O_DIRECT`, for reading blobs past the page
    /// cache (`drop_cache`; planet: `posix_fadvise` after each `pread` kept
    /// a quarter of the threads in `lru_add_drain_all`).
    direct: Option<&'m File>,
    /// The blobs leave the page cache: the index drops the pages it walked.
    drop_cache: bool,
}

/// Walk the fields of a protobuf message: f(field, varint value, bytes).
fn pb_fields<'a>(b: &'a [u8], mut f: impl FnMut(u64, u64, &'a [u8])) -> Result<()> {
    pb_walk(b, |field, _, v, r| f(field, v, r))
}

/// `pb_fields` that also says whether a field is length-delimited (else a
/// varint).
fn pb_walk<'a>(b: &'a [u8], mut f: impl FnMut(u64, bool, u64, &'a [u8])) -> Result<()> {
    let mut p = 0;
    while p < b.len() {
        let k = get_uv(b, &mut p).context("corrupt PBF data")?;
        match k & 7 {
            0 => {
                let v = get_uv(b, &mut p).context("corrupt PBF data")?;
                f(k >> 3, false, v, &[]);
            }
            2 => {
                let l = get_uv(b, &mut p).context("corrupt PBF data")? as usize;
                let r = b.get(p..p.checked_add(l).context("corrupt PBF data")?).context("truncated PBF data")?;
                f(k >> 3, true, 0, r);
                p += l;
            }
            _ => bail!("corrupt PBF data"),
        }
    }
    Ok(())
}

/// The groups of a block, as far as a way block needs them.
struct Group<'a> {
    /// Nodes in the group.
    earlier: bool,
    /// Relations in the group.
    later: bool,
    ways: Vec<&'a [u8]>,
}

/// The date granularity and groups of a `PrimitiveBlock` message; the
/// string table as ranges of `dec` in `strs`.
fn block_groups<'a>(dec: &'a [u8], strs: &mut Vec<(u32, u32)>) -> Result<(i64, Vec<Group<'a>>)> {
    let (mut table, mut groups, mut gran) = (&[][..], Vec::new(), 1000i64);
    pb_walk(dec, |f, _, v, r| match f {
        1 => table = r,
        2 => groups.push(r),
        18 => gran = v as i32 as i64,
        _ => {}
    })?;
    strs.clear();
    let base = dec.as_ptr() as usize;
    pb_walk(table, |f, _, _, r| {
        if f == 1 {
            let s = r.as_ptr() as usize - base;
            strs.push((s as u32, (s + r.len()) as u32));
        }
    })?;
    let mut out = Vec::with_capacity(groups.len());
    for g in groups {
        let mut gr = Group { earlier: false, later: false, ways: Vec::new() };
        let mut dense = Vec::new();
        pb_walk(g, |f, _, _, r| match f {
            1 => gr.earlier = true,
            2 => dense.push(r),
            3 => gr.ways.push(r),
            4 => gr.later = true,
            _ => {}
        })?;
        // Dense nodes count where they have ids.
        for d in dense {
            pb_walk(d, |f, _, _, r| gr.earlier |= f == 1 && !r.is_empty())?;
        }
        out.push(gr);
    }
    Ok((gran, out))
}

/// A `Way` message: id and meta data here, keys, values and node ids
/// (delta-decoded) in the vectors given.
struct RawWay {
    id: i64,
    version: Option<i32>,
    timestamp: Option<i64>,
    changeset: Option<i64>,
    uid: Option<i32>,
    user: Option<u32>,
}

impl RawWay {
    fn parse(b: &[u8], keys: &mut Vec<u32>, vals: &mut Vec<u32>, refs: &mut Vec<Id>) -> Result<RawWay> {
        keys.clear();
        vals.clear();
        refs.clear();
        let mut w = RawWay { id: 0, version: None, timestamp: None, changeset: None, uid: None, user: None };
        let mut info = &[][..];
        let mut bad = false;
        // A repeated number, packed or not.
        fn each(packed: bool, v: u64, r: &[u8], bad: &mut bool, mut put: impl FnMut(u64)) {
            if !packed {
                return put(v);
            }
            let mut p = 0;
            while p < r.len() {
                match get_uv(r, &mut p) {
                    Some(x) => put(x),
                    None => return *bad = true,
                }
            }
        }
        let mut at = 0i64;
        pb_walk(b, |f, packed, v, r| match f {
            1 => w.id = v as i64,
            2 => each(packed, v, r, &mut bad, |x| keys.push(x as u32)),
            3 => each(packed, v, r, &mut bad, |x| vals.push(x as u32)),
            4 => info = r,
            8 => each(packed, v, r, &mut bad, |x| {
                at = at.wrapping_add(unzz(x));
                refs.push(at as Id);
            }),
            _ => {}
        })?;
        if bad {
            bail!("corrupt PBF data");
        }
        pb_walk(info, |f, _, v, _| match f {
            1 => w.version = Some(v as i32),
            2 => w.timestamp = Some(v as i64),
            3 => w.changeset = Some(v as i64),
            4 => w.uid = Some(v as i32),
            5 => w.user = Some(v as u32),
            _ => {}
        })?;
        Ok(w)
    }
}

impl<'m> Blobs<'m> {
    /// Find the blobs; returns the header of the file.
    fn index(&self) -> Result<PbfHeader> {
        let r = self.index_inner();
        let mut st = self.st.lock().unwrap_or_else(|e| e.into_inner());
        st.1 = true;
        drop(st);
        self.cv.notify_all();
        r
    }

    fn index_inner(&self) -> Result<PbfHeader> {
        use std::os::fd::AsRawFd;
        let m = self.map;
        let mut header = PbfHeader::default();
        let mut found = Vec::new();
        let mut p = 0;
        let mut dropped = 0;
        while p < m.len() {
            let hl = u32::from_be_bytes(m.get(p..p + 4).context("truncated PBF file")?.try_into()?) as usize;
            let h = m.get(p + 4..p + 4 + hl).context("truncated PBF file")?;
            let (mut kind, mut size) = (&[][..], 0usize);
            pb_fields(h, |f, v, b| match f {
                1 => kind = b,
                3 => size = v as usize,
                _ => {}
            })?;
            let end = (p + 4 + hl).checked_add(size).filter(|&e| e <= m.len()).context("truncated PBF file")?;
            match kind {
                b"OSMData" => found.push((p, end)),
                b"OSMHeader" => {
                    let blob = BlobReader::new(&m[p..end]).next().context("no blob")??;
                    if let pbf::Decoded::Header(h) = pbf::decode_blob(&blob, |_| Ok(()))? {
                        header = h;
                    }
                }
                _ => {}
            }
            if found.len() >= 64 {
                self.st.lock().unwrap_or_else(|e| e.into_inner()).0.append(&mut found);
                self.cv.notify_all();
            }
            // The pages walked leave the mapping and the page cache: the
            // blobs are read apart (`block`), and pages still mapped could
            // not be dropped.
            if self.drop_cache && (end >> 30 > p >> 30 || end == m.len()) {
                let to = if end == m.len() { end } else { end & !((1 << 30) - 1) };
                let from = dropped;
                dropped = to;
                // SAFETY: whole pages of the mapping of the file, which is only
                // read (they read again from the file if touched), and an advice
                // on the open file.
                unsafe {
                    libc::madvise(m.as_ptr().add(from) as *mut libc::c_void, (to - from) & !4095, libc::MADV_DONTNEED);
                    libc::posix_fadvise(self.file.as_raw_fd(), from as i64, (to - from) as i64, libc::POSIX_FADV_DONTNEED);
                }
            }
            p = end;
        }
        self.st.lock().unwrap_or_else(|e| e.into_inner()).0.append(&mut found);
        Ok(header)
    }

    /// The range of blob `i`, once found; None beyond the last one.
    fn get(&self, i: usize) -> Option<(usize, usize)> {
        let mut st = self.st.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(&r) = st.0.get(i) {
                return Some(r);
            }
            if st.1 {
                return None;
            }
            st = self.cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// The number of blobs (waits for the index).
    fn total(&self) -> usize {
        let mut st = self.st.lock().unwrap_or_else(|e| e.into_inner());
        while !st.1 {
            st = self.cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        st.0.len()
    }

    /// The number of blobs found so far, and whether that is all.
    fn found(&self) -> (usize, bool) {
        let st = self.st.lock().unwrap_or_else(|e| e.into_inner());
        (st.0.len(), st.1)
    }

    /// Blob `i`, read with `pread`: through the mapping, a blob no longer
    /// in the page cache came in 4 KiB faults (planet, second pass: 42 of
    /// 96 threads waited in them).
    fn block(&self, i: usize, buf: &mut Vec<u8>) -> Result<Option<PrimitiveBlock>> {
        let Some(r) = self.read(i, buf)? else { return Ok(None) };
        let blob = BlobReader::new(&buf[r]).next().context("no blob")??;
        match blob.decode()? {
            BlobDecode::OsmData(b) => Ok(Some(b)),
            _ => Ok(None),
        }
    }

    /// Blob `i` read into `buf` (grown, never shrunk: a buffer per block of
    /// the planet's size came from the system and went back to it, and
    /// each such mmap/munmap stopped the page faults of all threads); where
    /// in `buf` it is.
    fn read(&self, i: usize, buf: &mut Vec<u8>) -> Result<Option<std::ops::Range<usize>>> {
        use std::os::unix::fs::FileExt;
        let Some((s, e)) = self.get(i) else { return Ok(None) };
        match self.direct {
            // Whole aligned pages into an aligned buffer, past the page cache.
            Some(f) => {
                let (a, b) = (s & !4095, (e + 4095) & !4095);
                if buf.len() < b - a + 4096 {
                    buf.resize(b - a + 4096, 0);
                }
                let off = buf.as_ptr().align_offset(4096);
                let dst = &mut buf[off..off + (b - a)];
                let mut got = 0;
                while got < e - a {
                    match f.read_at(&mut dst[got..], (a + got) as u64) {
                        Ok(0) => bail!("reading the PBF file: unexpected end"),
                        Ok(n) => got += n,
                        Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(err) => return Err(anyhow::Error::from(err).context("reading the PBF file")),
                    }
                }
                Ok(Some(off + (s - a)..off + (e - a)))
            }
            None => {
                if buf.len() < e - s {
                    buf.resize(e - s, 0);
                }
                self.file.read_exact_at(&mut buf[..e - s], s as u64).context("reading the PBF file")?;
                Ok(Some(0..e - s))
            }
        }
    }

    /// Blob `i` (of OSM data) inflated into `rb.dec`: a `PrimitiveBlock`
    /// message, for `Ctx::way_block`. False beyond the last blob.
    fn raw(&self, i: usize, rb: &mut RawBuf) -> Result<bool> {
        let RawBuf { file, dec } = rb;
        let Some(r) = self.read(i, file)? else { return Ok(false) };
        let b = &file[r];
        let hl = u32::from_be_bytes(b.get(..4).context("truncated PBF file")?.try_into()?) as usize;
        let blob = b.get(4 + hl..).context("truncated PBF file")?;
        let (mut raw, mut zlib, mut size) = (None, None, 0usize);
        pb_fields(blob, |f, v, d| match f {
            1 => raw = Some(d),
            2 => size = v as usize,
            3 => zlib = Some(d),
            _ => {}
        })?;
        dec.clear();
        match (raw, zlib) {
            (Some(d), _) => dec.extend_from_slice(d),
            (None, Some(z)) => {
                dec.reserve(size.min(64 << 20));
                let mut inf = flate2::Decompress::new(true);
                loop {
                    if dec.len() == dec.capacity() {
                        dec.reserve(dec.capacity().max(1 << 20));
                    }
                    let before = (inf.total_in(), inf.total_out());
                    let st = inf.decompress_vec(&z[inf.total_in() as usize..], dec, flate2::FlushDecompress::Finish).context("inflating a blob")?;
                    if st == flate2::Status::StreamEnd {
                        break;
                    }
                    if (inf.total_in(), inf.total_out()) == before && dec.len() < dec.capacity() {
                        bail!("inflating a blob: truncated data");
                    }
                }
            }
            _ => bail!("a blob neither raw nor compressed with zlib"),
        }
        Ok(true)
    }
}

// ---------------------------------------------------------------------------
// Records in memory.

fn put_uv(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push(v as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn get_uv(b: &[u8], pos: &mut usize) -> Option<u64> {
    let (mut v, mut shift) = (0u64, 0);
    loop {
        let byte = *b.get(*pos)?;
        *pos += 1;
        v |= ((byte & 0x7f) as u64) << shift;
        if byte < 0x80 {
            return Some(v);
        }
        shift += 7;
        if shift > 63 {
            return None;
        }
    }
}

/// The records of a block in a pass, made by its worker.
///
/// The node records of a pass are compact (`push_node`, `push_node_tag`,
/// read back by `Compact`): they hold the node id instead of the cell and
/// the id (the cell comes from the node store when they are packed), and
/// no lengths of key and value. In a block, the first record of a bucket
/// holds its id, the others the difference to the id of the record before
/// (ids grow within a block); a data record then holds its tags, and its
/// meta data as differences to that of the record before; a tag record its
/// key and value as the bytes it shares with those of the record before
/// and the bytes behind them. Germany: 9.2 GB of node records instead of
/// 14.7 GB.
#[derive(Default)]
struct Recs {
    bytes: Vec<u8>,
    /// Global bucket, start and end of each record.
    idx: Vec<(u32, u32, u32)>,
    lo: u32,
    wm: u32,
    /// Node records are compact.
    compact: bool,
    /// The free part of the worker's slab region (`PassMem`): start and length.
    region: (usize, usize),
    segs: Vec<(u32, u32)>,
}

fn zz(v: i64) -> u64 {
    ((v << 1) ^ (v >> 63)) as u64
}

fn unzz(v: u64) -> i64 {
    ((v >> 1) as i64) ^ -((v & 1) as i64)
}

/// Skip the tags of a data record (as `Writer::str` writes them).
fn skip_tags(b: &[u8], p: &mut usize) -> Option<()> {
    let n = get_uv(b, p)?;
    for _ in 0..2 * n {
        let l = get_uv(b, p)? as usize;
        *p = p.checked_add(l).filter(|&e| e <= b.len())?;
    }
    Some(())
}

/// The state of a bucket's compact node records in a block: the id, meta
/// data and tag record of the record before.
#[derive(Default)]
struct Compact {
    id: Id,
    meta: Meta,
    kv: Vec<u8>,
}

impl Compact {
    /// The id of the next record, from its code: bit 0 says it is the first
    /// of its bucket (`self` starts again), `skip` bits above it are for
    /// the caller.
    fn id(&mut self, code: u64, skip: u32) -> Id {
        if code & 1 == 1 {
            *self = Compact { kv: std::mem::take(&mut self.kv), ..Default::default() };
            self.kv.clear();
            self.id = code >> (1 + skip);
        } else {
            self.id += code >> (1 + skip);
        }
        self.id
    }

    /// Read a compact data record at `p` of `b`: its id, its value (as
    /// `put_node_record` without the position, then `put_meta_record`)
    /// appended to `out`.
    fn data(&mut self, b: &[u8], p: &mut usize, out: &mut Writer) -> Option<Id> {
        let code = get_uv(b, p)?;
        let id = self.id(code, 1);
        let s = *p;
        skip_tags(b, p)?;
        out.buf.extend_from_slice(&b[s..*p]);
        if code & 2 != 0 {
            let m = &mut self.meta;
            m.version = get_uv(b, p)? as u32;
            m.timestamp = m.timestamp.wrapping_add(unzz(get_uv(b, p)?));
            m.changeset = m.changeset.wrapping_add(unzz(get_uv(b, p)?) as u64);
            m.uid = m.uid.wrapping_add(unzz(get_uv(b, p)?) as u32);
            put_meta_record(out, m);
        }
        Some(id)
    }

    /// Read a compact tag record at `p` of `b`: its id, its key and value
    /// in `self.kv`.
    fn tag(&mut self, b: &[u8], p: &mut usize) -> Option<Id> {
        let id = self.id(get_uv(b, p)?, 0);
        let shared = get_uv(b, p)? as usize;
        let n = get_uv(b, p)? as usize;
        self.kv.truncate(shared);
        self.kv.extend_from_slice(b.get(*p..p.checked_add(n)?)?);
        *p += n;
        Some(id)
    }
}

impl Recs {
    #[inline]
    fn keeps(&self, gb: u32) -> bool {
        gb >= self.lo && gb < self.wm
    }

    #[inline]
    fn push(&mut self, gb: u32, key: &[u8], value: &[u8]) {
        if self.keeps(gb) {
            let s = self.bytes.len() as u32;
            crate::sorter::put_record(&mut self.bytes, key, value);
            self.idx.push((gb, s, self.bytes.len() as u32));
        }
    }

    /// A node data record (see `Recs`), for `finish` to code: the id, the
    /// tags as `put_node_record` writes them, a flag and the meta data.
    #[inline]
    fn push_node(&mut self, gb: u32, id: Id, tags: &[u8], meta: Option<&Meta>) {
        if self.keeps(gb) {
            let s = self.bytes.len() as u32;
            put_uv(&mut self.bytes, id);
            self.bytes.extend_from_slice(tags);
            match meta {
                Some(m) => {
                    self.bytes.push(1);
                    put_uv(&mut self.bytes, m.version as u64);
                    put_uv(&mut self.bytes, zz(m.timestamp));
                    put_uv(&mut self.bytes, m.changeset);
                    put_uv(&mut self.bytes, m.uid as u64);
                }
                None => self.bytes.push(0),
            }
            self.idx.push((gb, s, self.bytes.len() as u32));
        }
    }

    /// A node tag record (see `Recs`), for `finish` to code: the id, then
    /// key and value (a tag record without cell and id).
    #[inline]
    fn push_node_tag(&mut self, gb: u32, id: Id, kv: &[u8]) {
        if self.keeps(gb) {
            let s = self.bytes.len() as u32;
            put_uv(&mut self.bytes, id);
            put_uv(&mut self.bytes, kv.len() as u64);
            self.bytes.extend_from_slice(kv);
            self.idx.push((gb, s, self.bytes.len() as u32));
        }
    }

    /// The records ordered by bucket (and as pushed within one), in the
    /// slab region of the worker (`PassMem`); empties `self`. Node records
    /// become compact here (see `Recs`).
    fn finish(&mut self, mem: &PassMem) -> Result<BlockBuf> {
        self.idx.sort_unstable_by_key(|e| (e.0, e.1));
        // A compact record is 22 bytes longer at most (its meta data as
        // differences, a tag record's shared bytes), and each record may
        // start a bucket (8 bytes behind the records).
        let need = self.bytes.len() + 32 * self.idx.len() + 8;
        if self.region.1 < need {
            self.region = mem.region(need)?;
        }
        // SAFETY: memory of a slab of `mem` that no other block uses
        // (`PassMem::region`, then this worker's alone), readable and writable.
        let buf = unsafe { std::slice::from_raw_parts_mut(self.region.0 as *mut u8, need) };
        let mut data = Cursor { buf, n: 0 };
        let segs = &mut self.segs;
        segs.clear();
        let mut prev = Compact::default();
        let mut prev_kv = 0..0;
        for &(gb, s, e) in &self.idx {
            let new = segs.last().is_none_or(|l: &(u32, u32)| l.0 != gb);
            if new {
                segs.push((gb, data.n as u32));
            }
            let t = gb >> NB_BITS;
            if !self.compact || t == T_MEMBERS {
                data.put(&self.bytes[s as usize..e as usize]);
                continue;
            }
            let b = &self.bytes;
            let mut p = s as usize;
            let id = get_uv(b, &mut p).expect("a record just made");
            if new {
                prev = Compact::default();
                prev_kv = 0..0;
            }
            let d = if new { id } else { id - prev.id };
            prev.id = id;
            if t == T_DATA {
                let ts = p;
                skip_tags(b, &mut p).expect("a record just made");
                let te = p;
                let has = b[p] == 1;
                p += 1;
                data.uv(d << 2 | (has as u64) << 1 | new as u64);
                data.put(&b[ts..te]);
                if has {
                    let get = |p: &mut usize| get_uv(b, p).expect("a record just made");
                    let version = get(&mut p);
                    let (timestamp, changeset, uid) = (unzz(get(&mut p)), get(&mut p), get(&mut p) as u32);
                    let m = &mut prev.meta;
                    data.uv(version);
                    data.uv(zz(timestamp.wrapping_sub(m.timestamp)));
                    data.uv(zz(changeset.wrapping_sub(m.changeset) as i64));
                    data.uv(zz(uid.wrapping_sub(m.uid) as i32 as i64));
                    (m.timestamp, m.changeset, m.uid) = (timestamp, changeset, uid);
                }
            } else {
                let n = get_uv(b, &mut p).expect("a record just made") as usize;
                let kv = p..p + n;
                let shared = b[kv.clone()].iter().zip(&b[prev_kv.clone()]).take_while(|(x, y)| x == y).count();
                data.uv(d << 1 | new as u64);
                data.uv(shared as u64);
                data.uv((n - shared) as u64);
                data.put(&b[kv.start + shared..kv.end]);
                prev_kv = kv;
            }
        }
        // The bucket starts behind the records, aligned.
        let len = data.n;
        data.n = len.next_multiple_of(8);
        let at = data.n;
        for &(gb, s) in segs.iter() {
            data.put(&gb.to_ne_bytes());
            data.put(&s.to_ne_bytes());
        }
        let used = data.n;
        let block = BlockBuf { data: self.region.0 as *mut u8, len, segs: (self.region.0 + at) as *const (u32, u32), nsegs: segs.len() };
        self.region = (self.region.0 + used, self.region.1 - used);
        self.bytes.clear();
        self.idx.clear();
        Ok(block)
    }
}

/// Records of a block ordered by bucket, and where each bucket starts: in
/// a slab of the pass (`PassMem`), which outlives the block.
struct BlockBuf {
    data: *mut u8,
    len: usize,
    segs: *const (u32, u32),
    nsegs: usize,
}

// SAFETY: a block owns its part of the slab, changed through `&mut self` only.
unsafe impl Send for BlockBuf {}
unsafe impl Sync for BlockBuf {}

impl BlockBuf {
    fn data(&self) -> &[u8] {
        // SAFETY: `len` bytes written by `Recs::finish`, in a live slab.
        unsafe { std::slice::from_raw_parts(self.data, self.len) }
    }

    fn segs(&self) -> &[(u32, u32)] {
        // SAFETY: `nsegs` pairs written by `Recs::finish`, aligned, in a live slab.
        unsafe { std::slice::from_raw_parts(self.segs, self.nsegs) }
    }

    fn seg_end(&self, i: usize) -> usize {
        self.segs().get(i + 1).map_or(self.len, |s| s.1 as usize)
    }

    /// Drop the records of the buckets from `wm` on: their whole pages go
    /// back to the system (no other block has a byte in them; they read as
    /// zeros if touched again).
    fn cut(&mut self, wm: u32) {
        let n = self.segs().partition_point(|s| s.0 < wm);
        if n < self.nsegs {
            let keep = self.segs()[n].1 as usize;
            self.nsegs = n;
            let base = self.data as usize;
            let (from, to) = ((base + keep).next_multiple_of(4096), (base + self.len) & !4095);
            if to > from {
                // SAFETY: whole pages of the slab within this block's records, beyond `keep`.
                unsafe { libc::madvise(from as *mut libc::c_void, to - from, libc::MADV_DONTNEED) };
            }
            self.len = keep;
        }
    }
}

/// The records of the blocks of a pass, within its memory limit: when they
/// exceed it, the buckets from some point on are dropped (`wm`) and left to
/// the next pass.
struct PassStore {
    lo: u32,
    wm: AtomicU32,
    limit: usize,
    st: Mutex<PassState>,
    mem: PassMem,
}

struct PassState {
    blocks: Vec<BlockBuf>,
    bytes: usize,
    /// Record bytes of each global bucket.
    hist: Vec<u64>,
    /// The slabs of the blocks (after them: dropped last), from `take`.
    mem: Option<PassMem>,
}

impl PassStore {
    fn new(lo: u32, limit: usize, mem: PassMem) -> PassStore {
        PassStore { lo, wm: AtomicU32::new(BUCKETS), limit, st: Mutex::new(PassState { blocks: Vec::new(), bytes: 0, hist: vec![0; BUCKETS as usize], mem: None }), mem }
    }

    fn recs(&self, recs: &mut Recs) {
        (recs.lo, recs.wm) = (self.lo, self.wm.load(Relaxed));
    }

    fn insert(&self, mut b: BlockBuf) {
        let mut st = self.st.lock().unwrap_or_else(|e| e.into_inner());
        b.cut(self.wm.load(Relaxed));
        if b.len == 0 {
            return;
        }
        for (i, &(gb, s)) in b.segs().iter().enumerate() {
            st.hist[gb as usize] += (b.seg_end(i) - s as usize) as u64;
        }
        st.bytes += b.len;
        st.blocks.push(b);
        if st.bytes > self.limit {
            self.evict(&mut st);
        }
    }

    /// Lower the watermark to keep three quarters of the limit (one bucket at least).
    fn evict(&self, st: &mut PassState) {
        let wm = self.wm.load(Relaxed);
        let mut acc = 0;
        let mut new = wm;
        for gb in self.lo..wm {
            acc += st.hist[gb as usize];
            if acc as usize > self.limit / 10 * 9 {
                new = gb.max(self.lo + 1);
                break;
            }
        }
        if new >= wm {
            return;
        }
        self.wm.store(new, Relaxed);
        st.blocks.par_iter_mut().for_each(|b| b.cut(new));
        st.blocks.retain(|b| b.len > 0);
        st.bytes = st.blocks.iter().map(|b| b.len).sum();
        st.hist[new as usize..wm as usize].fill(0);
    }

    fn take(self) -> (u32, u32, PassState) {
        let mut st = self.st.into_inner().unwrap_or_else(|e| e.into_inner());
        st.mem = Some(self.mem);
        (self.lo, self.wm.load(Relaxed), st)
    }
}

// ---------------------------------------------------------------------------
// Things in file order.

/// Items by number, taken in order by one thread; the items put may run
/// ahead of the one taken by `ahead` at most (`put` waits).
struct Ordered<T> {
    st: Mutex<(BTreeMap<usize, T>, usize, bool)>,
    cv: Condvar,
    ahead: usize,
}

impl<T> Ordered<T> {
    fn new(first: usize, ahead: usize) -> Self {
        Ordered { st: Mutex::new((BTreeMap::new(), first, false)), cv: Condvar::new(), ahead }
    }

    fn put(&self, i: usize, v: T) {
        let mut st = self.st.lock().unwrap_or_else(|e| e.into_inner());
        while !st.2 && i >= st.1 + self.ahead {
            st = self.cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        if !st.2 {
            st.0.insert(i, v);
            drop(st);
            self.cv.notify_all();
        }
    }

    /// The next item; None once closed, or when `end(next)` says that no more come.
    fn next(&self, end: impl Fn(usize) -> bool) -> Option<(usize, T)> {
        let mut st = self.st.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if st.2 {
                return None;
            }
            let n = st.1;
            if let Some(v) = st.0.remove(&n) {
                st.1 += 1;
                drop(st);
                self.cv.notify_all();
                return Some((n, v));
            }
            if end(n) {
                return None;
            }
            st = self.cv.wait_timeout(st, Duration::from_millis(20)).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    fn close(&self) {
        self.st.lock().unwrap_or_else(|e| e.into_inner()).2 = true;
        self.cv.notify_all();
    }
}

/// The ids of a block with their cells, as `write_ids` makes the buckets of
/// the id index: the first and the last bucket of the block apart (they may
/// go on in the blocks before and after), those between encoded.
#[derive(Default)]
struct IdBlock {
    first: Id,
    last: Id,
    head: Option<(u64, Vec<(u16, Cell)>)>,
    mid: Part,
    tail: Option<(u64, Vec<(u16, Cell)>)>,
}

fn id_block(entries: &[(Id, Cell)]) -> IdBlock {
    let mask = (1u64 << ID_BUCKET_BITS) - 1;
    let bucket = |g: &[(Id, Cell)]| (g[0].0 >> ID_BUCKET_BITS, g.iter().map(|&(id, c)| ((id & mask) as u16, c)).collect::<Vec<_>>());
    let mut b = IdBlock::default();
    let mut groups = entries.chunk_by(|a, b| a.0 >> ID_BUCKET_BITS == b.0 >> ID_BUCKET_BITS);
    let Some(first) = groups.next() else { return b };
    (b.first, b.last) = (entries[0].0, entries[entries.len() - 1].0);
    b.head = Some(bucket(first));
    b.tail = groups.next_back().map(bucket);
    for g in groups {
        let (k, v) = bucket(g);
        b.mid.push(&k.to_be_bytes(), &codec::encode_id_bucket(&v));
    }
    b
}

/// The id index of a kind, from the blocks in file order.
struct IdStream {
    kind: Kind,
    sink: Sink,
    carry: Option<(u64, Vec<(u16, Cell)>)>,
    last: Option<Id>,
}

impl IdStream {
    fn add(&mut self, b: IdBlock) -> Result<()> {
        let Some(head) = b.head else { return Ok(()) };
        match self.last {
            Some(l) if b.first == l => return Err(twice(self.kind, l)),
            Some(l) if b.first < l => return Err(unsorted(&format!("{} {} follows {l}", self.kind.elem_type().name(), b.first))),
            _ => {}
        }
        self.last = Some(b.last);
        match &mut self.carry {
            Some((cb, ce)) if *cb == head.0 => ce.extend(head.1),
            _ => {
                self.emit()?;
                self.carry = Some(head);
            }
        }
        if b.tail.is_some() {
            self.emit()?;
            let mut mid = b.mid;
            while let Some((k, v)) = mid.next()? {
                self.sink.append(Raw::Ids(self.kind), k, v)?;
            }
            self.carry = b.tail;
        }
        Ok(())
    }

    fn emit(&mut self) -> Result<()> {
        if let Some((b, e)) = self.carry.take() {
            self.sink.append(Raw::Ids(self.kind), &b.to_be_bytes(), &codec::encode_id_bucket(&e))?;
        }
        Ok(())
    }

    fn finish(mut self) -> Result<()> {
        self.emit()?;
        self.sink.flush()
    }
}

/// What a block gives in file order (first pass of a kind only).
#[derive(Default)]
struct Extras {
    elements: usize,
    max_timestamp: i64,
    /// The last name of every uid of the block.
    users: Vec<(u32, String)>,
    ids: IdBlock,
    /// Nodes of the first and the last group of the block (`NodeStore`).
    head: Vec<(Id, Pt)>,
    tail: Vec<(Id, Pt)>,
    boxes: Vec<(Id, Rect, u32, bool)>,
    /// The member ways of area candidates (`Lookups::area_ways`).
    area_ways: Vec<AreaWay>,
}

/// What a block holds besides the kind of the pass.
#[derive(Default, Clone, Copy)]
struct Flags {
    earlier: bool,
    current: bool,
    later: bool,
}

/// Users of a block: the last name of each uid.
#[derive(Default)]
struct BlockUsers {
    names: rustc_hash::FxHashMap<u32, String>,
    last: (u32, *const u8, usize),
}

impl BlockUsers {
    fn note(&mut self, uid: u32, name: &str) {
        if self.last != (uid, name.as_ptr(), name.len()) {
            self.last = (uid, name.as_ptr(), name.len());
            match self.names.get_mut(&uid) {
                Some(n) if n != name => *n = name.to_string(),
                Some(_) => {}
                None => {
                    self.names.insert(uid, name.to_string());
                }
            }
        }
    }

    fn take(&mut self) -> Vec<(u32, String)> {
        self.last = (u32::MAX, std::ptr::null(), 0);
        self.names.drain().collect()
    }
}

// ---------------------------------------------------------------------------
// The import.

struct Ctx<'m> {
    blobs: Blobs<'m>,
    meta: bool,
    threads: usize,
    /// Threads packing a pass (`pack_threads`).
    pack: usize,
    start: Instant,
    /// Set on the first error: every thread stops.
    stop: AtomicBool,
    error: Mutex<Option<anyhow::Error>>,
    pending: Mutex<Vec<[u8; 16]>>,
    /// Memory for the block records of the passes.
    slabs: Arc<Slabs>,
}

impl Ctx<'_> {
    fn fail(&self, e: anyhow::Error) {
        let mut err = self.error.lock().unwrap_or_else(|e| e.into_inner());
        if err.is_none() {
            *err = Some(e);
        }
        self.stop.store(true, Relaxed);
    }

}

/// Per worker buffers.
#[derive(Default)]
struct Work {
    recs: Recs,
    w: Writer,
    key: Vec<u8>,
    nodes: Vec<(Id, Pt)>,
    ids: Vec<(Id, Cell)>,
    users: BlockUsers,
    out: Vec<u8>,
    at: Vec<(u64, usize)>,
    pos: Vec<Option<Pt>>,
    /// The blob read (`Blobs::read`), and a way block inflated (`Blobs::raw`).
    raw: RawBuf,
    /// The string table, keys and values of a way block (`Ctx::way_block`).
    strs: Vec<(u32, u32)>,
    keys: Vec<u32>,
    vals: Vec<u32>,
}

/// Buffers of `Blobs::raw`: the blob as read, and inflated.
#[derive(Default)]
struct RawBuf {
    file: Vec<u8>,
    dec: Vec<u8>,
}

/// What the passes of a kind read besides the blocks.
struct Lookups<'a> {
    store: &'a NodeStore,
    members: &'a IdSet,
    boxes: &'a Boxes,
    splits: &'a Splits,
    /// The member ways of the relations that are area candidates.
    area_ways: &'a IdSet,
}

impl Ctx<'_> {
    /// The records of the nodes of a block, and with `first` its extras.
    fn node_block(&self, b: &PrimitiveBlock, first: bool, look: &Lookups, wk: &mut Work) -> Result<(Flags, Extras)> {
        let mut fl = Flags::default();
        let mut ex = Extras::default();
        wk.nodes.clear();
        wk.ids.clear();
        let mut tags: Vec<(&str, &str)> = Vec::new();
        let mut last: Option<Id> = None;
        let Work { recs, w, key, nodes, ids, users, .. } = wk;
        let meta_on = self.meta;
        let mut node = |id: i64, lat: f64, lon: f64, tags: &[(&str, &str)], meta: Option<Meta>, user: Option<&str>| -> Result<()> {
            pbf::check_id(id)?;
            let id = id as Id;
            if id >= MAX_NODE_ID {
                FALLBACK.store(true, Relaxed);
                bail!("node {id}: the in-memory import takes node ids below {MAX_NODE_ID}");
            }
            match last {
                Some(l) if l == id => return Err(twice(Kind::Node, id)),
                Some(l) if l > id => return Err(unsorted(&format!("node {id} follows {l}"))),
                _ => last = Some(id),
            }
            let pos = pbf::node_pos(id as i64, lat, lon, false)?;
            let cell = Cell::tile(crate::geo::tile_of(pos));
            let ck = chunk_key(cell, id);
            if first {
                nodes.push((id, pos));
                ids.push((id, cell));
                ex.elements += 1;
            }
            w.buf.clear();
            // `put_node_record` without the position, which the store has.
            w.varint(tags.len() as u64);
            for (k, v) in tags {
                w.str(k);
                w.str(v);
            }
            let mut kept = None;
            if let Some(m) = meta {
                ex.max_timestamp = ex.max_timestamp.max(m.timestamp);
                if meta_on {
                    kept = Some(m);
                    if first {
                        users.note(m.uid, user.unwrap_or(""));
                    }
                }
            }
            let gb = T_DATA << NB_BITS | look.splits.data(&ck);
            if recs.compact {
                recs.push_node(gb, id, &w.buf, kept.as_ref());
            } else {
                if let Some(m) = &kept {
                    put_meta_record(w, m);
                }
                recs.push(gb, &ck, &w.buf);
            }
            for (k, v) in tags {
                put_tag_record(key, k, v, cell, id);
                let gb = T_TAGS << NB_BITS | look.splits.tags(key);
                if recs.compact {
                    recs.push_node_tag(gb, id, &key[..key.len() - 13]);
                } else {
                    recs.push(gb, key, &[]);
                }
            }
            Ok(())
        };
        for g in b.groups() {
            fl.later |= g.ways().len() > 0 || g.relations().len() > 0;
            for n in g.nodes() {
                fl.current = true;
                let info = n.info();
                tags.clear();
                tags.extend(n.tags());
                pbf::sort_tags(&mut tags);
                let meta = pbf::meta_of(info.version().unwrap_or(0), info.milli_timestamp().unwrap_or(0), info.changeset().unwrap_or(0), info.uid().unwrap_or(0));
                node(n.id(), n.lat(), n.lon(), &tags, meta, info.user().and_then(|u| u.ok()))?;
            }
            for n in g.dense_nodes() {
                fl.current = true;
                tags.clear();
                tags.extend(n.tags());
                pbf::sort_tags(&mut tags);
                let (meta, user) = match n.info() {
                    Some(i) => (pbf::meta_of(i.version(), i.milli_timestamp(), i.changeset(), i.uid()), i.user().ok()),
                    None => (None, None),
                };
                node(n.id(), n.lat(), n.lon(), &tags, meta, user)?;
            }
        }
        if first {
            ex.users = users.take();
            ex.ids = id_block(ids);
            // The first and the last group may go on in the blocks before
            // and after: the thread in file order places them.
            let mut groups = nodes.chunk_by(|a, b| a.0 >> 8 == b.0 >> 8);
            if let Some(h) = groups.next() {
                ex.head = h.to_vec();
                if let Some(t) = groups.next_back() {
                    ex.tail = t.to_vec();
                    let mid = &nodes[h.len()..nodes.len() - t.len()];
                    look.store.put_groups(mid, &mut wk.out, &mut wk.at)?;
                }
            }
        }
        Ok((fl, ex))
    }

    /// The records of the ways of a block (`dec`, a `PrimitiveBlock`
    /// message, decoded here as `osmpbf` does), and with `first` its
    /// extras.
    fn way_block(&self, dec: &[u8], first: bool, look: &Lookups, wk: &mut Work) -> Result<(Flags, Extras)> {
        let mut fl = Flags::default();
        let mut ex = Extras::default();
        wk.ids.clear();
        let mut last: Option<Id> = None;
        let mut pending: Vec<[u8; 16]> = Vec::new();
        let mut tags: Vec<(&str, &str)> = Vec::new();
        let (mut refs, mut tiles): (Vec<Id>, Vec<u32>) = (Vec::new(), Vec::new());
        let (mut strs, mut keys, mut vals) = (std::mem::take(&mut wk.strs), std::mem::take(&mut wk.keys), std::mem::take(&mut wk.vals));
        let (gran, groups) = block_groups(dec, &mut strs)?;
        let string = |i: u32| -> Option<&str> {
            let &(s, e) = strs.get(i as usize)?;
            std::str::from_utf8(&dec[s as usize..e as usize]).ok()
        };
        for g in &groups {
            fl.earlier |= g.earlier;
            fl.later |= g.later;
            // As `pbf::convert` and `way_geometry`, without a `Way`.
            for &wb in &g.ways {
                fl.current = true;
                let way = RawWay::parse(wb, &mut keys, &mut vals, &mut refs)?;
                pbf::check_id(way.id)?;
                let id = way.id as Id;
                match last {
                    Some(l) if l == id => return Err(twice(Kind::Way, id)),
                    Some(l) if l > id => return Err(unsorted(&format!("way {id} follows {l}"))),
                    _ => last = Some(id),
                }
                let meta = pbf::meta_of(way.version.unwrap_or(0), way.timestamp.map_or(0, |t| t.wrapping_mul(gran)), way.changeset.unwrap_or(0), way.uid.unwrap_or(0));
                // `osmpbf::TagIter`: up to the first pair with a key or value
                // that is not in the string table or not UTF-8.
                tags.clear();
                for (&k, &v) in keys.iter().zip(&vals) {
                    match (string(k), string(v)) {
                        (Some(k), Some(v)) => tags.push((k, v)),
                        _ => break,
                    }
                }
                pbf::sort_tags(&mut tags);
                wk.pos.clear();
                tiles.clear();
                let (mut bbox, mut missing) = (Rect::EMPTY, false);
                for &n in &refs {
                    let p = look.store.get(n);
                    wk.pos.push(p);
                    match p {
                        Some(p) => {
                            bbox.extend(p);
                            tiles.push(crate::geo::tile_of(p));
                        }
                        None => missing = true,
                    }
                }
                let idx = crate::geo::cpp_calc_index(&tiles);
                let cell = crate::geo::anchor_cell(&bbox);
                if first {
                    ex.elements += 1;
                    wk.ids.push((id, cell));
                    if missing {
                        for (&n, q) in refs.iter().zip(&wk.pos) {
                            if q.is_none() {
                                let mut k = [0u8; 16];
                                k[..8].copy_from_slice(&n.to_be_bytes());
                                k[8..].copy_from_slice(&id.to_be_bytes());
                                pending.push(k);
                            }
                        }
                    }
                    if look.members.contains(id) {
                        ex.boxes.push((id, bbox, idx, !missing));
                    }
                    if look.area_ways.contains(id) {
                        ex.area_ways.push(AreaWay::new(id, idx, &refs, wk.pos.iter().copied()));
                    }
                }
                let user = way.user.and_then(string);
                let (refs, tags) = (&refs, &tags);
                // The value of `put_way`.
                self.element(look, wk, first, &mut ex, cell, id, tags, meta.as_ref(), user, |o| {
                    o.varint(idx as u64);
                    o.varint(missing as u64 | (bbox.is_empty() as u64) << 1);
                    if !bbox.is_empty() {
                        put_rect(o, &bbox);
                    }
                    o.varint(refs.len() as u64);
                    let mut p = 0i64;
                    for &n in refs {
                        o.zigzag((n as i64).wrapping_sub(p));
                        p = n as i64;
                    }
                    o.varint(tags.len() as u64);
                    for (k, v) in tags {
                        o.str(k);
                        o.str(v);
                    }
                });
            }
        }
        (wk.strs, wk.keys, wk.vals) = (strs, keys, vals);
        if first {
            ex.users = wk.users.take();
            ex.ids = id_block(&wk.ids);
            if !pending.is_empty() {
                self.pending.lock().unwrap_or_else(|e| e.into_inner()).append(&mut pending);
            }
        }
        Ok((fl, ex))
    }

    /// The records of the relations of a block, and with `first` its extras.
    fn rel_block(&self, b: &PrimitiveBlock, first: bool, look: &Lookups, wk: &mut Work) -> Result<(Flags, Extras)> {
        let mut fl = Flags::default();
        let mut ex = Extras::default();
        wk.ids.clear();
        let mut last: Option<Id> = None;
        for g in b.groups() {
            fl.earlier |= g.nodes().len() > 0 || g.dense_nodes().len() > 0 || g.ways().len() > 0;
            for rel in g.relations() {
                fl.current = true;
                let Some(c) = pbf::convert(Element::Relation(rel), false)? else { continue };
                let Elem::Relation(mut r) = c.elem else { unreachable!() };
                match last {
                    Some(l) if l == r.id => return Err(twice(Kind::Relation, r.id)),
                    Some(l) if l > r.id => return Err(unsorted(&format!("relation {} follows {l}", r.id))),
                    _ => last = Some(r.id),
                }
                (r.bbox, r.idx, r.spatial) = relation_geometry(&r, |n| look.store.get(n), |w| look.boxes.get(w));
                let cell = r.cell();
                if first {
                    ex.elements += 1;
                    wk.ids.push((r.id, cell));
                }
                for m in &r.members {
                    let mut k = [0u8; 18];
                    k[0] = m.mtype.code();
                    k[1..9].copy_from_slice(&(m.id >> 8).to_be_bytes());
                    k[9] = (m.id & 255) as u8;
                    k[10..].copy_from_slice(&r.id.to_be_bytes());
                    wk.recs.push(T_MEMBERS << NB_BITS | member_bucket(&k), &k, &[]);
                }
                let rtags: Vec<(&str, &str)> = r.tags.iter().collect();
                self.element(look, wk, first, &mut ex, cell, r.id, &rtags, c.meta.as_ref(), c.user.as_deref(), |o| put_rel(o, &r));
            }
        }
        if first {
            ex.users = wk.users.take();
            ex.ids = id_block(&wk.ids);
        }
        Ok((fl, ex))
    }

    /// The data and tag records of a way or relation (as `Encoded::element`).
    #[allow(clippy::too_many_arguments)]
    fn element(&self, look: &Lookups, wk: &mut Work, first: bool, ex: &mut Extras, cell: Cell, id: Id, tags: &[(&str, &str)], meta: Option<&Meta>, user: Option<&str>, value: impl FnOnce(&mut Writer)) {
        let ck = chunk_key(cell, id);
        let gb = T_DATA << NB_BITS | look.splits.data(&ck);
        if let Some(m) = meta {
            ex.max_timestamp = ex.max_timestamp.max(m.timestamp);
            if self.meta && first {
                wk.users.note(m.uid, user.unwrap_or(""));
            }
        }
        if wk.recs.keeps(gb) {
            wk.w.buf.clear();
            value(&mut wk.w);
            if let (Some(m), true) = (meta, self.meta) {
                put_meta_record(&mut wk.w, m);
            }
            wk.recs.push(gb, &ck, &wk.w.buf);
        }
        for (k, v) in tags.iter() {
            put_tag_record(&mut wk.key, k, v, cell, id);
            wk.recs.push(T_TAGS << NB_BITS | look.splits.tags(&wk.key), &wk.key, &[]);
        }
    }

    /// One pass over the blocks of `kind` from block `start` (to block
    /// `end`, if known): the records of the buckets from `lo` on that fit
    /// `limit`. With `stream` (the first pass), the extras of the blocks go
    /// to it in file order, and the pass ends at the first block with a
    /// later kind, which it returns (else the number of blocks).
    fn pass(&self, kind: Kind, start: usize, end: Option<usize>, store: &PassStore, look: &Lookups, mut stream: Option<&mut dyn FnMut(Extras) -> Result<()>>) -> Result<usize> {
        let first = stream.is_some();
        let next = AtomicUsize::new(start);
        let limit = AtomicUsize::new(end.map_or(usize::MAX, |e| e + 1));
        // The last block with elements of the kind.
        let last_current = AtomicUsize::new(0);
        let ordered: Ordered<Extras> = Ordered::new(start, 4 * self.threads);
        // A later pass reads while the pass before it is packed for the
        // writer, which is the bottleneck: half the threads read (planet,
        // way pass 2: all of them kept the writer 0.8 busy for 30 s, half of
        // them 1.0 busy; 18 s sooner done).
        let readers = if first { self.threads } else { (self.threads / 2).max(1) };
        let worker = || {
            let mut wk = Work::default();
            loop {
                if self.stop.load(Relaxed) {
                    break;
                }
                let i = next.fetch_add(1, Relaxed);
                if i >= limit.load(Relaxed) {
                    break;
                }
                let r = caught(|| -> Result<Option<Extras>> {
                    // Way blocks decoded here (`Ctx::way_block`), the others by `osmpbf`.
                    let b = if kind == Kind::Way { None } else { self.blobs.block(i, &mut wk.raw.file)? };
                    if if kind == Kind::Way { !self.blobs.raw(i, &mut wk.raw)? } else { b.is_none() } {
                        // Beyond the last blob, or another type of blob.
                        if self.blobs.found().1 && i >= self.blobs.found().0 {
                            return Ok(None);
                        }
                        return Ok(Some(Extras::default()));
                    }
                    store.recs(&mut wk.recs);
                    wk.recs.compact = kind == Kind::Node;
                    let (fl, ex) = match (kind, &b) {
                        (Kind::Way, _) => {
                            let raw = std::mem::take(&mut wk.raw);
                            let r = self.way_block(&raw.dec, first, look, &mut wk);
                            wk.raw = raw;
                            r?
                        }
                        (Kind::Node, Some(b)) => self.node_block(b, first, look, &mut wk)?,
                        (_, Some(b)) => self.rel_block(b, first, look, &mut wk)?,
                        (_, None) => unreachable!("a block read above"),
                    };
                    if fl.earlier && i != start {
                        return Err(unsorted(&format!("a {} block follows one of a later type", kind.elem_type().name())));
                    }
                    if fl.later {
                        limit.fetch_min(i + 1, Relaxed);
                    }
                    if fl.current {
                        last_current.fetch_max(i, Relaxed);
                    }
                    store.insert(wk.recs.finish(&store.mem)?);
                    Ok(Some(ex))
                });
                match r {
                    Ok(Some(ex)) => {
                        if first {
                            ordered.put(i, ex);
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        self.fail(e);
                        ordered.close();
                        break;
                    }
                }
            }
        };
        let streamed = std::thread::scope(|s| -> Result<()> {
            let workers: Vec<_> = (0..readers).map(|_| std::thread::Builder::new().name("import read".into()).spawn_scoped(s, &worker)).collect::<std::io::Result<_>>()?;
            let mut r = Ok(());
            if let Some(stream) = stream.as_mut() {
                let end = |n: usize| {
                    let (found, done) = self.blobs.found();
                    n >= limit.load(Relaxed) || (done && n >= found) || self.stop.load(Relaxed)
                };
                while let Some((_, ex)) = ordered.next(end) {
                    if let Err(e) = stream(ex) {
                        self.fail(e);
                        break;
                    }
                }
            }
            // Workers ahead of the end wait no more.
            ordered.close();
            for w in workers {
                if w.join().is_err() {
                    r = Err(anyhow::anyhow!("a reading thread of the import panicked"));
                }
            }
            r
        });
        if let Some(e) = self.error.lock().unwrap_or_else(|e| e.into_inner()).take() {
            return Err(e);
        }
        streamed?;
        let lim = limit.load(Relaxed);
        let total = self.blobs.total();
        let boundary = if lim <= total { lim - 1 } else { total };
        if last_current.load(Relaxed) > boundary {
            return Err(unsorted(&format!("{} blocks follow blocks of a later type", kind.elem_type().name())));
        }
        Ok(boundary)
    }

    /// Bucket boundaries for `kind` from a sample: about 1024 of the blocks
    /// from `start` on, every 16th record of them (the same records as the
    /// passes make, all in bucket 0 here).
    fn sample(&self, kind: Kind, start: usize, look: &Lookups) -> Result<Splits> {
        let total = self.blobs.total();
        let step = (total.saturating_sub(start) / 1024).max(1);
        let none = Splits::default();
        let look = Lookups { splits: &none, ..*look };
        let parts: Vec<(Vec<u128>, Vec<(u128, u128)>)> = (start..total)
            .step_by(step)
            .collect::<Vec<_>>()
            .into_par_iter()
            .map(|i| -> Result<(Vec<u128>, Vec<(u128, u128)>)> {
                let mut wk = Work::default();
                (wk.recs.lo, wk.recs.wm) = (0, BUCKETS);
                let (mut data, mut tags) = (Vec::new(), Vec::new());
                let read = if kind == Kind::Way {
                    let mut raw = std::mem::take(&mut wk.raw);
                    let got = self.blobs.raw(i, &mut raw)?;
                    if got {
                        self.way_block(&raw.dec, false, &look, &mut wk)?;
                    }
                    got
                } else {
                    match self.blobs.block(i, &mut wk.raw.file)? {
                        Some(b) => {
                            if kind == Kind::Node { self.node_block(&b, false, &look, &mut wk)? } else { self.rel_block(&b, false, &look, &mut wk)? };
                            true
                        }
                        None => false,
                    }
                };
                if read {
                    for (n, &(gb, s, _)) in wk.recs.idx.iter().enumerate() {
                        if n % 16 != 0 {
                            continue;
                        }
                        let mut p = s as usize;
                        let (k, _) = record_at(&wk.recs.bytes, &mut p).context("corrupt record")?;
                        match gb >> NB_BITS {
                            T_DATA => data.push(be16(k)),
                            T_TAGS => tags.push(tag_key(k)),
                            _ => {}
                        }
                    }
                }
                Ok((data, tags))
            })
            .collect::<Result<_>>()?;
        let (mut data, mut tags) = (Vec::new(), Vec::new());
        for (d, t) in parts {
            data.extend(d);
            tags.extend(t);
        }
        Ok(Splits { data: Splits::bounds(data), tags: Splits::bounds(tags) })
    }

    /// The ids of the ways that are members of relations, from the blocks of
    /// relations (found by bisection from block `start` on); with `areas`
    /// also the relations that are area candidates (`areas::is_candidate`).
    fn member_ways(&self, start: usize, areas: bool) -> Result<(IdSet, Vec<Relation>)> {
        let total = self.blobs.total();
        // The first block with relations, or with neither nodes nor ways.
        let rels = |i: usize| -> Result<bool> {
            Ok(match self.blobs.block(i, &mut Vec::new())? {
                Some(b) => b.groups().any(|g| g.relations().len() > 0) || b.groups().all(|g| g.nodes().len() == 0 && g.dense_nodes().len() == 0 && g.ways().len() == 0),
                None => true,
            })
        };
        let (mut lo, mut hi) = (start, total);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if rels(mid)? { hi = mid } else { lo = mid + 1 }
        }
        let lists: Vec<(Vec<Id>, Vec<Relation>)> = (lo.saturating_sub(1).max(start)..total)
            .into_par_iter()
            .map(|i| -> Result<(Vec<Id>, Vec<Relation>)> {
                let (mut v, mut cands) = (Vec::new(), Vec::new());
                if let Some(b) = self.blobs.block(i, &mut Vec::new())? {
                    for g in b.groups() {
                        for r in g.relations() {
                            v.extend(r.members().filter(|m| m.member_type == osmpbf::RelMemberType::Way).map(|m| m.member_id as Id));
                            // As the relation pass makes the relation (`rel_block`).
                            if areas && r.tags().any(|(k, _)| areas::CANDIDATE_KEYS.contains(&k)) {
                                if let Some(Change { elem: Elem::Relation(r), .. }) = pbf::convert(Element::Relation(r), false)? {
                                    if areas::is_candidate(&r.tags) {
                                        cands.push(r);
                                    }
                                }
                            }
                        }
                    }
                }
                Ok((v, cands))
            })
            .collect::<Result<_>>()?;
        let members = IdSet::new(lists.iter().flat_map(|l| l.0.iter()).copied());
        Ok((members, lists.into_iter().flat_map(|l| l.1).collect()))
    }
}

/// Sorted records in a slice, as `Records`.
struct SliceRecs<'a> {
    recs: &'a [(&'a [u8], &'a [u8])],
    pos: usize,
}

impl Records for SliceRecs<'_> {
    fn next(&mut self) -> Result<Option<(&[u8], &[u8])>> {
        let r = self.recs.get(self.pos).copied();
        self.pos += 1;
        Ok(r)
    }
}

/// Records `0..n` of a `Get`, as `Records`.
struct GetRecs<'g, 'a> {
    get: Get<'g, 'a>,
    n: usize,
    pos: usize,
}

impl Records for GetRecs<'_, '_> {
    fn next(&mut self) -> Result<Option<(&[u8], &[u8])>> {
        if self.pos == self.n {
            return Ok(None);
        }
        self.pos += 1;
        Ok(Some((self.get)(self.pos - 1)))
    }
}

type Out = Vec<(Raw, Part)>;

/// Output parts that went to the writer, for the packing threads again
/// (each one held the chunks of a stretch, some MiB: see `Slabs`).
struct Spare {
    parts: Mutex<Vec<Part>>,
    max: usize,
}

impl Spare {
    fn take(&self) -> Part {
        self.parts.lock().unwrap_or_else(|e| e.into_inner()).pop().unwrap_or_default()
    }

    fn give(&self, mut p: Part) {
        if p.data.capacity() <= SCRATCH_CAP {
            p.clear();
            let mut parts = self.parts.lock().unwrap_or_else(|e| e.into_inner());
            if parts.len() < self.max {
                parts.push(p);
            }
        }
    }
}

/// Pack the sorted records `0..n` of table `t` of `kind`.
fn encode_range(kind: Kind, t: u32, n: usize, get: Get, store: &NodeStore, spare: &Spare) -> Result<Out> {
    fn elems<T: Chunked>(kind: Kind, n: usize, get: Get, spare: &Spare, decode: impl Fn(&[u8], &[u8]) -> Result<(T, Option<MetaRec>)>) -> Result<Out> {
        let (mut d, mut m) = (spare.take(), spare.take());
        let mut c = ElemChunker::new(kind);
        for i in 0..n {
            let (k, v) = get(i);
            let (e, mr) = decode(k, v)?;
            c.push(&mut d, &mut m, e, mr, k.len() + v.len())?;
        }
        c.finish(&mut d, &mut m)?;
        Ok(vec![(Raw::Chunks(Table::Data(kind)), d), (Raw::Chunks(Table::Meta(kind)), m)])
    }
    let mut src = GetRecs { get, n, pos: 0 };
    match t {
        T_DATA => match kind {
            Kind::Node => elems(kind, n, get, spare, |k, v| {
                let (cell, id) = split_key(k)?;
                let pos = store.get(id).context("a node without a position")?;
                let mut r = Reader::new(v);
                let node = Node { id, pos, tags: get_tags(&mut r)?, expires: NOW };
                Ok((node, meta_behind(cell, id, &mut r)?))
            }),
            Kind::Way => elems(kind, n, get, spare, way_from),
            _ => elems(kind, n, get, spare, rel_from),
        },
        T_TAGS => {
            let mut p = spare.take();
            write_tags(&mut p, Raw::Tags(kind), &mut src)?;
            Ok(vec![(Raw::Tags(kind), p)])
        }
        _ => {
            let mut p = spare.take();
            write_members(&mut p, Raw::RelMembers, &mut src)?;
            Ok(vec![(Raw::RelMembers, p)])
        }
    }
}

/// `encode_range` for a big bucket: parts of about a stretch packed in
/// parallel, split between entries.
fn encode_split(kind: Kind, t: u32, n: usize, get: Get, store: &NodeStore, spare: &Spare) -> Result<Out> {
    let mut cuts = vec![0];
    let mut bytes = 0;
    for i in 0..n {
        let (k, v) = get(i);
        bytes += k.len() + v.len();
        if bytes >= STRETCH && i + 1 < n {
            let g = group_len(t, k);
            let next = get(i + 1).0;
            if next.len() < g || next[..g] != k[..g] {
                cuts.push(i + 1);
                bytes = 0;
            }
        }
    }
    cuts.push(n);
    let outs: Vec<Out> = cuts.par_windows(2).map(|w| encode_range(kind, t, w[1] - w[0], &|i| get(w[0] + i), store, spare)).collect::<Result<_>>()?;
    Ok(outs.into_iter().flatten().collect())
}

/// Bytes of a key that records of one entry share: a split of a sorted
/// bucket must not fall between two of them.
fn group_len(t: u32, k: &[u8]) -> usize {
    match t {
        T_DATA => k.len(),
        T_TAGS => k.len() - 8,
        _ => 9,
    }
}

/// A scratch buffer kept by a packing thread is this large at most.
const SCRATCH_CAP: usize = 2 * STRETCH;
/// The scratch buffers of all packing threads take this much per thread at
/// most.
const SCRATCH_PER_THREAD: usize = 128 << 20;

/// Buffers of a packing thread, kept from stretch to stretch (each one
/// some MiB: see `Slabs`) up to `SCRATCH_CAP` each and
/// `SCRATCH_PER_THREAD` times the threads in all (a big bucket's are
/// dropped).
#[derive(Default)]
struct Scratch {
    /// Compact node records made again: their keys and values, and where
    /// each record's key and value start (a record ends where the next
    /// starts; usize: a big bucket (`BIG`) may make more than 4 GiB).
    keys: Writer,
    values: Writer,
    at: Vec<(usize, usize)>,
    /// Other records (empty between stretches).
    recs: Vec<(&'static [u8], &'static [u8])>,
    order: Vec<(u64, u64, u32)>,
    /// Bytes counted in the total of all threads.
    counted: usize,
}

impl Scratch {
    fn bytes(&self) -> usize {
        fn b<T>(v: &Vec<T>) -> usize {
            v.capacity() * std::mem::size_of::<T>()
        }
        b(&self.keys.buf) + b(&self.values.buf) + b(&self.at) + b(&self.recs) + b(&self.order)
    }

    /// Drop the buffers above the caps; `kept` is the total of all threads.
    fn trim(&mut self, kept: &AtomicUsize, threads: usize) {
        fn cap<T>(v: &mut Vec<T>) {
            if v.capacity() * std::mem::size_of::<T>() > SCRATCH_CAP {
                *v = Vec::new();
            }
        }
        cap(&mut self.keys.buf);
        cap(&mut self.values.buf);
        cap(&mut self.at);
        cap(&mut self.recs);
        cap(&mut self.order);
        let now = self.bytes();
        let all = kept.fetch_add(now, Relaxed) + now - self.counted;
        kept.fetch_sub(self.counted, Relaxed);
        self.counted = now;
        if all > threads * SCRATCH_PER_THREAD {
            kept.fetch_sub(now, Relaxed);
            *self = Scratch::default();
        }
    }
}

/// Sort and pack the records of a pass, a stretch per worker, and append
/// the chunks to `sink` in key order.
fn encode_pass(ctx: &Ctx, kind: Kind, lo: u32, wm: u32, st: PassState, store: &NodeStore, mut sink: Sink) -> Result<()> {
    let PassState { blocks, hist, mem, .. } = st;
    // Stretches: buckets in a row of one table, of STRETCH bytes or more;
    // a big bucket alone.
    let mut stretches: Vec<(u32, u32, bool)> = Vec::new();
    let mut acc = 0usize;
    for gb in lo..wm {
        let n = hist[gb as usize] as usize;
        if n == 0 {
            continue;
        }
        // Compact node records (`Recs`) are about a third of their size
        // when packed: as many records per stretch as for the others (else
        // the arrays of a stretch being sorted took 38 GB more on Germany).
        let n = if kind == Kind::Node && gb >> NB_BITS != T_MEMBERS { 3 * n } else { n };
        let same = stretches.last().is_some_and(|s: &(u32, u32, bool)| !s.2 && s.0 >> NB_BITS == gb >> NB_BITS && acc < STRETCH);
        if n > BIG {
            stretches.push((gb, gb + 1, true));
            acc = STRETCH;
        } else if same {
            stretches.last_mut().expect("a stretch").1 = gb + 1;
            acc += n;
        } else {
            stretches.push((gb, gb + 1, false));
            acc = n;
        }
    }
    // Where the records of each stretch are in the blocks.
    let starts: Vec<u32> = stretches.iter().map(|s| s.0).collect();
    let per_block: Vec<Vec<(u32, u32, u32)>> = blocks
        .par_iter()
        .map(|b| {
            let mut v: Vec<(u32, u32, u32)> = Vec::new();
            for (i, &(gb, s)) in b.segs().iter().enumerate() {
                let k = (starts.partition_point(|&x| x <= gb) - 1) as u32;
                let e = b.seg_end(i) as u32;
                match v.last_mut() {
                    Some(l) if l.0 == k => l.2 = e,
                    _ => v.push((k, s, e)),
                }
            }
            v
        })
        .collect();
    let mut spans: Vec<Vec<(u32, u32, u32)>> = (0..stretches.len()).map(|_| Vec::new()).collect();
    for (bi, v) in per_block.into_iter().enumerate() {
        for (k, s, e) in v {
            spans[k as usize].push((bi as u32, s, e));
        }
    }
    let ordered: Ordered<Result<Out>> = Ordered::new(0, 2 * ctx.pack);
    let spare = Spare { parts: Mutex::new(Vec::new()), max: ctx.pack };
    let next = AtomicUsize::new(0);
    // Bytes of the scratch buffers kept by all threads (`Scratch::trim`).
    let kept = AtomicUsize::new(0);
    let work = |k: usize, sc: &mut Scratch| -> Result<Out> {
        let (gb, _, big) = stretches[k];
        let t = gb >> NB_BITS;
        // Compact node records (see `Recs`): keys and values made again.
        let compact = kind == Kind::Node && t != T_MEMBERS;
        let Scratch { keys, values, at, recs, order, .. } = sc;
        (keys.buf.clear(), values.buf.clear(), at.clear());
        let mut recs: Vec<(&[u8], &[u8])> = std::mem::take(recs).into_iter().map(|_| unreachable!()).collect();
        for &(bi, s, e) in &spans[k] {
            let d = &blocks[bi as usize].data()[s as usize..e as usize];
            let mut p = 0;
            if compact {
                let mut c = Compact::default();
                while p < d.len() {
                    let (k0, v0) = (keys.buf.len(), values.buf.len());
                    let id = if t == T_DATA { c.data(d, &mut p, values) } else { c.tag(d, &mut p) }.context("corrupt record")?;
                    let pos = store.get(id).context("a node without a position")?;
                    let cell = Cell::tile(crate::geo::tile_of(pos));
                    if t == T_DATA {
                        keys.buf.extend_from_slice(&chunk_key(cell, id));
                    } else {
                        keys.buf.extend_from_slice(&c.kv);
                        keys.buf.extend_from_slice(&cell.to_bytes());
                        keys.buf.extend_from_slice(&id.to_be_bytes());
                    }
                    at.push((k0, v0));
                }
                continue;
            }
            while p < d.len() {
                recs.push(record_at(d, &mut p).context("corrupt record")?);
            }
        }
        let out = {
            let (keys, values, at, recs) = (&keys.buf, &values.buf, &*at, &recs);
            let made = |i: usize| {
                let ((k0, v0), (k1, v1)) = (at[i], at.get(i + 1).copied().unwrap_or((keys.len(), values.len())));
                (&keys[k0..k1], &values[v0..v1])
            };
            let read = |i: usize| recs[i];
            let (src, n): (Get, usize) = if compact { (&made, at.len()) } else { (&read, recs.len()) };
            sort_recs(t, n, src, big, order);
            let order = &*order;
            let get = |i: usize| src(order[i].2 as usize);
            if big { encode_split(kind, t, n, &get, store, &spare) } else { encode_range(kind, t, n, &get, store, &spare) }
        };
        recs.clear();
        sc.recs = recs.into_iter().map(|_| unreachable!()).collect();
        sc.trim(&kept, ctx.pack);
        out
    };
    let n = stretches.len();
    let worker = || {
        let mut sc = Scratch::default();
        loop {
            if ctx.stop.load(Relaxed) {
                break;
            }
            let k = next.fetch_add(1, Relaxed);
            if k >= n {
                break;
            }
            let r = caught(|| work(k, &mut sc));
            let failed = r.is_err();
            ordered.put(k, r);
            if failed {
                break;
            }
        }
        kept.fetch_sub(sc.counted, Relaxed);
    };
    let r = std::thread::scope(|s| -> Result<()> {
        let workers: Vec<_> = (0..ctx.pack).map(|_| std::thread::Builder::new().name("import pack".into()).spawn_scoped(s, &worker)).collect::<std::io::Result<_>>()?;
        let mut r = Ok(());
        while let Some((_, out)) = ordered.next(|k| k >= n || ctx.stop.load(Relaxed)) {
            let sent = out.and_then(|out| {
                for (raw, mut part) in out {
                    while let Some((k, v)) = part.next()? {
                        sink.append(raw, k, v)?;
                    }
                    spare.give(part);
                }
                Ok(())
            });
            if let Err(e) = sent {
                r = Err(e);
                break;
            }
        }
        ordered.close();
        for w in workers {
            if w.join().is_err() && r.is_ok() {
                r = Err(anyhow::anyhow!("a packing thread of the import panicked"));
            }
        }
        r
    });
    // The records are done with: freed by another thread meanwhile.
    std::thread::spawn(move || drop((blocks, spans, mem)));
    r?;
    if ctx.stop.load(Relaxed) {
        bail!("import stopped");
    }
    sink.flush()
}

/// What `import_pbf` returns: elements read, newest timestamp, the header.
pub struct Imported {
    pub elements: usize,
    pub max_timestamp: i64,
    pub header: PbfHeader,
    /// The areas built (`BulkOptions::areas`).
    pub areas: Option<AreaReport>,
}

/// Give the pages of `maps` back to the system, in pieces on the threads of
/// the current pool; the mappings stay (with no memory).
fn give_back(maps: &[&Mapping]) {
    let pieces: Vec<(usize, usize)> = maps.iter().flat_map(|m| (0..m.len).step_by(PIECE).map(|at| (m.ptr as usize + at, PIECE.min(m.len - at)))).collect();
    pieces.par_iter().with_max_len(1).for_each(|&(at, len)| {
        // SAFETY: a range of a mapping of ours that nothing uses any more.
        unsafe { libc::madvise(at as *mut libc::c_void, len, libc::MADV_DONTNEED) };
    });
}

/// Lower the priority of this thread to the lowest: it takes the processors
/// the others leave idle.
fn idle_priority() {
    // SAFETY: changes the nice value of this thread only.
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, libc::gettid() as libc::id_t, 19);
    }
}

/// Import a PBF file into an empty database (see the module comment).
pub fn import_pbf(db: &Db, path: &Path, opts: &BulkOptions) -> Result<Imported> {
    if !db.is_empty()? {
        bail!("the bulk import needs an empty database");
    }
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    // SAFETY: the file is only read; a change of it while mapped is the caller's error.
    let map = unsafe { Mmap::map(&file)? };
    let threads = threads();
    // LMDB takes its dirty pages from the C allocator, page by page. Growing
    // or trimming its heaps, or mapping a large value, changes the mappings
    // of the process, and on kernels before 6.4 that waits for the page
    // faults of all other threads: the writing thread stood still for
    // seconds while the others filled memory (Germany: 0 MB/s written for
    // 4 s of packing). The heaps grow in large steps and stay.
    #[cfg(target_env = "gnu")]
    // SAFETY: settings of the C allocator; no pointers involved.
    unsafe {
        libc::mallopt(libc::M_MMAP_MAX, 0);
        libc::mallopt(libc::M_TOP_PAD, 64 << 20);
        libc::mallopt(libc::M_TRIM_THRESHOLD, i32::MAX);
    }
    // SAFETY: sysconf reads a system value.
    let phys = unsafe { libc::sysconf(libc::_SC_PHYS_PAGES) }.max(0) as usize * 4096;
    // A budget of more than half the memory: the blobs read and the database
    // pages written leave the page cache (`Blobs::block`, `Db::unsynced_with`).
    // Planet: the passes and the node store took 350 GB, the page cache held
    // 124-149 GB more, and every new page waited for reclaim (and swap).
    let drop_cache = opts.memory > phys / 2;
    let memory = budget(opts.memory, phys);
    // Most of the memory for this import: what a pass frees stays for the
    // next one (`Allocator::keep`). With a smaller budget it goes back as
    // usual (BW at --memory 16384: 3 GB more anonymous memory, no faster).
    if let (true, Some(a)) = (drop_cache, allocator()) {
        (a.keep)();
    }
    let direct = if drop_cache {
        use std::os::unix::fs::OpenOptionsExt;
        File::options().read(true).custom_flags(libc::O_DIRECT).open(path).ok()
    } else {
        None
    };
    let ctx = Ctx {
        blobs: Blobs { map: &map, file: &file, st: Mutex::new((Vec::new(), false)), cv: Condvar::new(), direct: direct.as_ref(), drop_cache },
        meta: opts.meta,
        threads,
        pack: pack_threads(threads, memory),
        start: Instant::now(),
        stop: AtomicBool::new(false),
        error: Mutex::new(None),
        pending: Mutex::new(Vec::new()),
        slabs: Arc::new(Slabs { free: Mutex::new(Vec::new()), keep: drop_cache }),
    };
    db.begin_import()?;
    let mut txn = db.write()?;
    txn.set_info(IMPORT_RUNNING, "1")?;
    if !opts.meta {
        txn.set_info("meta", "no")?;
    }
    let mut app = Appender::new(txn);
    app.checkpoint()?;
    let unsynced = db.unsynced_with(drop_cache)?;
    let mut jobs = Jobs::new(db, COMMIT_BYTES);
    // The node store: about 7 bytes a node, some 0.8 times the file.
    let store = NodeStore::new((8 * map.len()).max(1 << 30))?;
    let store_guess = map.len() / 10 * 8;
    let mut users: rustc_hash::FxHashMap<u32, String> = Default::default();
    let (mut elements, mut max_timestamp) = (0usize, 0i64);
    let mut boxes = Boxes::default();
    let mut members = IdSet::default();
    // The areas: the candidate relations (read after the nodes), the
    // geometries of their member ways (from the first pass over the ways),
    // then built on threads of the lowest priority while the import goes on.
    let (mut candidates, mut area_ways) = (Vec::new(), IdSet::default());
    let mut area_report: Option<AreaReport> = None;
    let result = std::thread::scope(|s| -> Result<PbfHeader> {
        let index = s.spawn(|| ctx.blobs.index());
        let mut encoding: Option<std::thread::ScopedJoinHandle<Result<()>>> = None;
        let mut building: Option<std::thread::ScopedJoinHandle<Result<AreaReport>>> = None;
        let mut releasing: Option<std::thread::ScopedJoinHandle<()>> = None;
        // Record bytes of the pass being packed (`encoding`).
        let mut inflight = 0usize;
        let mut start = 0;
        let run = (|| -> Result<()> {
            for kind in [Kind::Node, Kind::Way, Kind::Relation] {
                let name = kind.elem_type().name();
                // The blocks of the kind: from `first` to `last` (known after the first pass).
                let first = start;
                let mut last = None;
                let mut lo = 0;
                let mut pass_no = 0;
                let splits = ctx.sample(kind, first, &Lookups { store: &store, members: &members, boxes: &boxes, splits: &Splits::default(), area_ways: &area_ways })?;
                crate::say!("import: {name} buckets sampled ({:.0?}): {} data, {} tag buckets", ctx.start.elapsed(), splits.data.len() + 1, splits.tags.len() + 1);
                loop {
                    pass_no += 1;
                    let reserve = reserve(threads, memory) + if kind == Kind::Node && pass_no == 1 { store_guess } else { store.bytes() } + boxes.0.len() * 40;
                    // Four fifths of the rest for the records of two passes:
                    // the one read and the one packed meanwhile. When the pass
                    // packed leaves less than a third of that, its packing
                    // ends first (the writer is busy anyway): a pass that
                    // takes little reads all the blocks of the kind as well.
                    let room = memory.saturating_sub(reserve) / 5 * 4;
                    if inflight > 0 && room.saturating_sub(inflight) < room / 3 {
                        if let Some(h) = encoding.take() {
                            h.join().unwrap_or_else(|_| Err(anyhow::anyhow!("a packing thread of the import panicked")))?;
                        }
                        inflight = 0;
                    }
                    let limit = room.saturating_sub(inflight).max(256 << 20);
                    let pass = PassStore::new(lo, limit, PassMem::new(&ctx.slabs));
                    let look = Lookups { store: &store, members: &members, boxes: &boxes, splits: &splits, area_ways: &area_ways };
                    if pass_no == 1 {
                        let mut ids = IdStream { kind, sink: jobs.sink(&mut app, false)?, carry: None, last: None };
                        let mut nodes = Vec::new();
                        let mut new_boxes = Vec::new();
                        let mut found_ways = Vec::new();
                        let mut placed: (Vec<u8>, Vec<(u64, usize)>) = Default::default();
                        let mut stream = |ex: Extras| -> Result<()> {
                            const STEP: usize = 50_000_000;
                            if (elements + ex.elements) / STEP > elements / STEP {
                                crate::say!("import: {} elements read ({:.0?})", (elements + ex.elements) / STEP * STEP, ctx.start.elapsed());
                            }
                            elements += ex.elements;
                            max_timestamp = max_timestamp.max(ex.max_timestamp);
                            for (uid, name) in &ex.users {
                                note_user(&mut users, *uid, name);
                            }
                            ids.add(ex.ids)?;
                            new_boxes.extend(ex.boxes);
                            found_ways.extend(ex.area_ways);
                            // Node groups at the ends of blocks.
                            if !ex.head.is_empty() {
                                if nodes.last().is_some_and(|l: &(Id, Pt)| l.0 >> 8 == ex.head[0].0 >> 8) {
                                    nodes.extend(ex.head);
                                } else {
                                    store.put_groups(&nodes, &mut placed.0, &mut placed.1)?;
                                    nodes = ex.head;
                                }
                                if !ex.tail.is_empty() {
                                    store.put_groups(&nodes, &mut placed.0, &mut placed.1)?;
                                    nodes = ex.tail;
                                }
                            }
                            Ok(())
                        };
                        let b = ctx.pass(kind, first, None, &pass, &look, Some(&mut stream))?;
                        store.put_groups(&nodes, &mut placed.0, &mut placed.1)?;
                        ids.finish()?;
                        // The block at `b` holds the next kind, and maybe the end of this one.
                        last = Some(b.min(ctx.blobs.total().saturating_sub(1)).max(first));
                        if kind == Kind::Way {
                            boxes = Boxes(new_boxes);
                            if opts.areas {
                                let rels = std::mem::take(&mut candidates);
                                let ctx = &ctx;
                                let nodes: usize = found_ways.iter().map(|w| w.geom.as_ref().map_or(0, Vec::len)).sum();
                                // The area tables go to the writing thread as soon as they are built.
                                let mut sink = jobs.sink(&mut app, false)?;
                                crate::say!("import: area ways read ({:.0?}): {} candidates, {} ways, {} nodes", ctx.start.elapsed(), rels.len(), found_ways.len(), nodes);
                                building = Some(std::thread::Builder::new().name("import areas".into()).spawn_scoped(s, move || {
                                    idle_priority();
                                    let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).thread_name(|_| "import areas".into()).start_handler(|_| idle_priority()).build()?;
                                    let t = pool.install(|| areas::build_tables(rels, found_ways));
                                    drop(pool);
                                    crate::say!("import: areas built ({:.0?}): {} of {} candidates", ctx.start.elapsed(), t.report.created, t.report.candidates);
                                    t.write(&mut sink)?;
                                    sink.flush()?;
                                    crate::say!("import: area tables queued ({:.0?})", ctx.start.elapsed());
                                    Ok(t.report)
                                })?);
                            }
                        }
                        start = b;
                    } else {
                        ctx.pass(kind, first, last, &pass, &look, None)?;
                    }
                    let (plo, wm, st) = pass.take();
                    let mib = |t: u32| st.hist[(t << NB_BITS) as usize..((t + 1) << NB_BITS) as usize].iter().sum::<u64>() >> 20;
                    crate::say!(
                        "import: {name} pass {pass_no} read ({:.0?}): {} MiB of records (data {}, tags {}, members {}){}",
                        ctx.start.elapsed(),
                        st.bytes >> 20,
                        mib(T_DATA),
                        mib(T_TAGS),
                        mib(T_MEMBERS),
                        if wm < BUCKETS { format!(", up to bucket {wm} of {BUCKETS}") } else { String::new() }
                    );
                    // At most two passes in memory: the one packed, the one read.
                    if let Some(h) = encoding.take() {
                        h.join().unwrap_or_else(|_| Err(anyhow::anyhow!("a packing thread of the import panicked")))?;
                    }
                    let sink = jobs.sink(&mut app, false)?;
                    let done = wm >= BUCKETS;
                    inflight = st.bytes;
                    let ctx = &ctx;
                    let store = &store;
                    encoding = Some(std::thread::Builder::new().name("import pack".into()).spawn_scoped(s, move || {
                        if let Err(e) = encode_pass(ctx, kind, plo, wm, st, store, sink) {
                            ctx.fail(e);
                            bail!("import stopped");
                        }
                        if done {
                            crate::say!("import: {name} tables built ({:.0?})", ctx.start.elapsed());
                        }
                        Ok(())
                    })?);
                    if done {
                        break;
                    }
                    lo = wm;
                }
                if kind == Kind::Node {
                    (members, candidates) = ctx.member_ways(start, opts.areas)?;
                    area_ways = IdSet::new(candidates.iter().flat_map(|r| r.members.iter().filter(|m| m.mtype == ElemType::Way).map(|m| m.id)));
                }
            }
            // All passes are read: the kept slabs are given back while the
            // last ones are packed (on idle processors), not at the end.
            let ctx = &ctx;
            releasing = Some(std::thread::Builder::new().name("import release".into()).spawn_scoped(s, move || {
                idle_priority();
                let kept = std::mem::take(&mut *ctx.slabs.free.lock().unwrap_or_else(|e| e.into_inner()));
                if let Ok(pool) = rayon::ThreadPoolBuilder::new().num_threads(threads).thread_name(|_| "import release".into()).start_handler(|_| idle_priority()).build() {
                    pool.install(|| give_back(&kept.iter().collect::<Vec<_>>()));
                }
                std::mem::forget(kept);
            })?);
            Ok(())
        })();
        if let Err(e) = run {
            ctx.fail(e);
        }
        if let Some(h) = encoding.take() {
            match h.join() {
                Ok(Err(e)) => ctx.fail(e),
                Err(_) => ctx.fail(anyhow::anyhow!("a packing thread of the import panicked")),
                Ok(Ok(())) => {}
            }
        }
        if let Some(h) = releasing.take() {
            let _ = h.join();
        }
        if let Some(h) = building.take() {
            match h.join() {
                Ok(Err(e)) => ctx.fail(e),
                Err(_) => ctx.fail(anyhow::anyhow!("a thread building the areas panicked")),
                Ok(Ok(r)) => area_report = Some(r),
            }
        }
        let header = index.join().unwrap_or_else(|_| Err(anyhow::anyhow!("the index thread panicked")));
        if let Some(e) = ctx.error.lock().unwrap_or_else(|e| e.into_inner()).take() {
            return Err(e);
        }
        header
    });
    // The writing thread's error first: the others stopped because of it.
    let written = jobs.wait(&mut app, db);
    let header = written.and(result)?;
    crate::say!("import: tables written ({:.0?})", ctx.start.elapsed());
    let mut pending = std::mem::take(&mut *ctx.pending.lock().unwrap_or_else(|e| e.into_inner()));
    pending.par_sort_unstable();
    pending.dedup();
    let recs: Vec<(&[u8], &[u8])> = pending.iter().map(|k| (&k[..], &[][..])).collect();
    write_keys(&mut app, Raw::Pending, &mut SliceRecs { recs: &recs, pos: 0 })?;
    let mut users: Vec<(u32, String)> = users.into_iter().collect();
    users.sort_unstable();
    for (uid, name) in users {
        app.txn().set_user(uid, &name)?;
    }
    app.txn().delete_info(IMPORT_RUNNING)?;
    unsynced.sync()?;
    crate::say!("import: synced ({:.0?})", ctx.start.elapsed());
    app.commit()?;
    db.end_import()?;
    // The big structures go with the process; the pages of the node store
    // and of the kept slabs are given back here, on all threads (the exit
    // gives back the memory of a process on one thread: planet, 400 GB in
    // some 16 s).
    let mut maps: Vec<&Mapping> = vec![&store.dir, &store.arena];
    let kept = std::mem::take(&mut *ctx.slabs.free.lock().unwrap_or_else(|e| e.into_inner()));
    maps.extend(&kept);
    give_back(&maps);
    crate::say!("import: memory given back ({:.0?})", ctx.start.elapsed());
    std::mem::forget(kept);
    std::mem::forget(store);
    std::mem::forget(boxes);
    Ok(Imported { elements, max_timestamp, header, areas: area_report })
}

#[cfg(test)]
mod tests {
    //! The in-memory import against the `Loader` plus `make_areas`, on a
    //! small PBF file written here (protobuf and zlib by hand).
    use super::*;
    use crate::import::{ImportOptions, ImportReport, import_file_with, set_base_timestamp};
    use flate2::{Compression, write::ZlibEncoder};
    use std::io::Write;

    fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("overpass-mem-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    // --- A minimal PBF writer ---------------------------------------------

    fn uv(o: &mut Vec<u8>, mut v: u64) {
        while v >= 0x80 {
            o.push(v as u8 | 0x80);
            v >>= 7;
        }
        o.push(v as u8);
    }

    fn zz(v: i64) -> u64 {
        ((v << 1) ^ (v >> 63)) as u64
    }

    fn num(o: &mut Vec<u8>, f: u64, v: u64) {
        uv(o, f << 3);
        uv(o, v);
    }

    fn bytes(o: &mut Vec<u8>, f: u64, b: &[u8]) {
        uv(o, f << 3 | 2);
        uv(o, b.len() as u64);
        o.extend_from_slice(b);
    }

    fn packed(o: &mut Vec<u8>, f: u64, vs: impl IntoIterator<Item = u64>) {
        let mut b = Vec::new();
        vs.into_iter().for_each(|v| uv(&mut b, v));
        bytes(o, f, &b);
    }

    /// Delta-coded and zigzag-coded (the `sint64` deltas of the format).
    fn deltas(vs: impl IntoIterator<Item = i64>) -> Vec<u64> {
        let mut last = 0i64;
        vs.into_iter()
            .map(|v| {
                let d = zz(v - last);
                last = v;
                d
            })
            .collect()
    }

    struct M {
        version: i32,
        secs: i64,
        changeset: i64,
        uid: i32,
        user: &'static str,
    }

    type T = Vec<(String, String)>;

    enum E {
        N { id: i64, lat: f64, lon: f64, tags: T, meta: Option<M> },
        W { id: i64, refs: Vec<i64>, tags: T, meta: Option<M> },
        R { id: i64, members: Vec<(u64, i64, &'static str)>, tags: T, meta: Option<M> },
    }

    /// The string table of a block (index 0 is the empty string).
    struct Strings(Vec<String>, std::collections::HashMap<String, u64>);

    impl Strings {
        fn new() -> Strings {
            Strings(vec![String::new()], [(String::new(), 0)].into_iter().collect())
        }

        fn get(&mut self, s: &str) -> u64 {
            if let Some(&i) = self.1.get(s) {
                return i;
            }
            self.0.push(s.to_string());
            self.1.insert(s.to_string(), self.0.len() as u64 - 1);
            self.0.len() as u64 - 1
        }
    }

    fn info(o: &mut Vec<u8>, m: &M, st: &mut Strings) {
        let mut b = Vec::new();
        num(&mut b, 1, m.version as u64);
        num(&mut b, 2, m.secs as u64);
        num(&mut b, 3, m.changeset as u64);
        num(&mut b, 4, m.uid as u64);
        num(&mut b, 5, st.get(m.user));
        bytes(o, 4, &b);
    }

    fn keys_vals(o: &mut Vec<u8>, tags: &T, st: &mut Strings) {
        packed(o, 2, tags.iter().map(|(k, _)| st.get(k)).collect::<Vec<_>>());
        packed(o, 3, tags.iter().map(|(_, v)| st.get(v)).collect::<Vec<_>>());
    }

    /// A `PrimitiveBlock` of elements of one kind (nodes as dense nodes, a
    /// node without meta data with zeros there, as osmium writes it).
    fn block(els: &[&E]) -> Vec<u8> {
        let mut st = Strings::new();
        let mut group = Vec::new();
        if let E::N { .. } = els[0] {
            let none = M { version: 0, secs: 0, changeset: 0, uid: 0, user: "" };
            let nodes: Vec<(i64, f64, f64, &T, &M)> = els
                .iter()
                .map(|e| match e {
                    E::N { id, lat, lon, tags, meta } => (*id, *lat, *lon, tags, meta.as_ref().unwrap_or(&none)),
                    _ => unreachable!("one kind per block"),
                })
                .collect();
            let mut di = Vec::new();
            packed(&mut di, 1, nodes.iter().map(|n| n.4.version as u64).collect::<Vec<_>>());
            packed(&mut di, 2, deltas(nodes.iter().map(|n| n.4.secs)));
            packed(&mut di, 3, deltas(nodes.iter().map(|n| n.4.changeset)));
            packed(&mut di, 4, deltas(nodes.iter().map(|n| n.4.uid as i64)));
            let sids: Vec<i64> = nodes.iter().map(|n| st.get(n.4.user) as i64).collect();
            packed(&mut di, 5, deltas(sids));
            let mut kv = Vec::new();
            for n in &nodes {
                for (k, v) in n.3 {
                    kv.push(st.get(k));
                    kv.push(st.get(v));
                }
                kv.push(0);
            }
            let mut d = Vec::new();
            packed(&mut d, 1, deltas(nodes.iter().map(|n| n.0)));
            bytes(&mut d, 5, &di);
            packed(&mut d, 8, deltas(nodes.iter().map(|n| (n.1 * 1e7).round() as i64)));
            packed(&mut d, 9, deltas(nodes.iter().map(|n| (n.2 * 1e7).round() as i64)));
            packed(&mut d, 10, kv);
            bytes(&mut group, 2, &d);
        } else {
            for e in els {
                let mut b = Vec::new();
                match e {
                    E::W { id, refs, tags, meta } => {
                        num(&mut b, 1, *id as u64);
                        keys_vals(&mut b, tags, &mut st);
                        if let Some(m) = meta {
                            info(&mut b, m, &mut st);
                        }
                        packed(&mut b, 8, deltas(refs.iter().copied()));
                        bytes(&mut group, 3, &b);
                    }
                    E::R { id, members, tags, meta } => {
                        num(&mut b, 1, *id as u64);
                        keys_vals(&mut b, tags, &mut st);
                        if let Some(m) = meta {
                            info(&mut b, m, &mut st);
                        }
                        packed(&mut b, 8, members.iter().map(|m| st.get(m.2)).collect::<Vec<_>>());
                        packed(&mut b, 9, deltas(members.iter().map(|m| m.1)));
                        packed(&mut b, 10, members.iter().map(|m| m.0).collect::<Vec<_>>());
                        bytes(&mut group, 4, &b);
                    }
                    E::N { .. } => unreachable!("one kind per block"),
                }
            }
        }
        let mut table = Vec::new();
        for s in &st.0 {
            bytes(&mut table, 1, s.as_bytes());
        }
        let mut out = Vec::new();
        bytes(&mut out, 1, &table);
        bytes(&mut out, 2, &group);
        out
    }

    /// One blob of the file: the header length, `BlobHeader`, `Blob` (zlib).
    fn blob(file: &mut Vec<u8>, kind: &str, data: &[u8]) {
        let mut z = ZlibEncoder::new(Vec::new(), Compression::default());
        z.write_all(data).unwrap();
        let mut b = Vec::new();
        num(&mut b, 2, data.len() as u64);
        bytes(&mut b, 3, &z.finish().unwrap());
        let mut h = Vec::new();
        bytes(&mut h, 1, kind.as_bytes());
        num(&mut h, 3, b.len() as u64);
        file.extend_from_slice(&(h.len() as u32).to_be_bytes());
        file.extend_from_slice(&h);
        file.extend_from_slice(&b);
    }

    fn kind_of(e: &E) -> u8 {
        match e {
            E::N { .. } => 0,
            E::W { .. } => 1,
            E::R { .. } => 2,
        }
    }

    /// A PBF file of `els` in the order given, at most `per_block` elements
    /// a block and one kind in each, with a header that says the file is
    /// sorted and holds a replication timestamp and sequence number.
    fn pbf(els: &[E], per_block: usize) -> Vec<u8> {
        let mut file = Vec::new();
        let mut h = Vec::new();
        bytes(&mut h, 4, b"OsmSchema-V0.6");
        bytes(&mut h, 4, b"DenseNodes");
        bytes(&mut h, 5, b"Sort.Type_then_ID");
        bytes(&mut h, 16, b"overpass test");
        num(&mut h, 32, 1_700_000_000);
        num(&mut h, 33, 4242);
        blob(&mut file, "OSMHeader", &h);
        let mut at = 0;
        while at < els.len() {
            let k = kind_of(&els[at]);
            let part: Vec<&E> = els[at..].iter().take(per_block).take_while(|e| kind_of(e) == k).collect();
            at += part.len();
            blob(&mut file, "OSMData", &block(&part));
        }
        file
    }

    // --- The data -----------------------------------------------------------

    fn tags(pairs: &[(&str, &str)]) -> T {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn node(nodes: &mut Vec<(i64, f64, f64)>, lat: f64, lon: f64) -> i64 {
        let id = 101 + nodes.len() as i64;
        nodes.push((id, lat, lon));
        id
    }

    /// The nodes of a rectangle, `steps` a side, not closed.
    fn ring(nodes: &mut Vec<(i64, f64, f64)>, lat0: f64, lon0: f64, lat1: f64, lon1: f64, steps: usize) -> Vec<i64> {
        let s = steps as f64;
        let mut p = Vec::new();
        (0..steps).for_each(|i| p.push(node(nodes, lat0, lon0 + (lon1 - lon0) * i as f64 / s)));
        (0..steps).for_each(|i| p.push(node(nodes, lat0 + (lat1 - lat0) * i as f64 / s, lon1)));
        (0..steps).for_each(|i| p.push(node(nodes, lat1, lon1 - (lon1 - lon0) * i as f64 / s)));
        (0..steps).for_each(|i| p.push(node(nodes, lat1 - (lat1 - lat0) * i as f64 / s, lon0)));
        p
    }

    fn closed(r: &[i64]) -> Vec<i64> {
        r.iter().copied().chain([r[0]]).collect()
    }

    /// Meta data of most elements: versions, uids and changesets up to
    /// their limits, timestamps that go down now and then, uid 0 with an
    /// empty name; none for every 11th.
    fn meta(i: i64) -> Option<M> {
        const USERS: [&str; 4] = ["anna", "bert", "", "Zoë"];
        let k = (i % 4) as usize;
        (i % 11 != 5).then(|| M {
            version: [1, 2, 65_535, i32::MAX][k],
            secs: 1_500_000_000 + (i * 7_919) % 100_000_000 - if i % 13 == 0 { 400_000_000 } else { 0 },
            changeset: 1 + (i * 104_729) % 1_000_000_000,
            uid: [1, 2, 0, i32::MAX][k],
            user: USERS[k],
        })
    }

    /// Area edge cases (the candidates of `rules/areas.osm3s` and some that
    /// fail), and nodes, ways and relations with and without meta data and
    /// tags. `big`: one node id beyond the node store (`MAX_NODE_ID`);
    /// `unsorted`: two relations out of order.
    fn data(big: bool, unsorted: bool) -> Vec<E> {
        let mut nodes: Vec<(i64, f64, f64)> = Vec::new();
        let nd = &mut nodes;
        let mut ways: Vec<(i64, Vec<i64>, T)> = Vec::new();
        let mut rels: Vec<(i64, Vec<(u64, i64, &'static str)>, T)> = Vec::new();
        let mp = |name: &str| tags(&[("type", "multipolygon"), ("name", name)]);
        let (n, w, r) = (0u64, 1u64, 2u64);
        // A closed way as the outer ring.
        let a = ring(nd, 48.0, 9.0, 48.01, 9.01, 1);
        ways.push((10, closed(&a), tags(&[("building", "yes")])));
        rels.push((10, vec![(w, 10, "outer")], mp("closed")));
        // A ring of two open ways, a boundary.
        let a = ring(nd, 48.1, 9.1, 48.2, 9.3, 3);
        let h = a.len() / 2;
        ways.push((11, a[..=h].to_vec(), T::new()));
        ways.push((12, a[h..].iter().copied().chain([a[0]]).collect(), T::new()));
        rels.push((11, vec![(w, 11, "outer"), (w, 12, "outer")], tags(&[("type", "boundary"), ("name", "two ways")])));
        // A broken ring: not closed.
        let a = ring(nd, 48.3, 9.0, 48.31, 9.01, 1);
        ways.push((13, a.clone(), T::new()));
        rels.push((12, vec![(w, 13, "outer")], mp("unclosed")));
        // A node that is not in the file.
        let a = ring(nd, 48.4, 9.0, 48.41, 9.01, 1);
        ways.push((14, a.iter().copied().chain([999_999, a[0]]).collect(), T::new()));
        rels.push((13, vec![(w, 14, "outer")], mp("missing node")));
        // A member way that is not in the file, and one that is.
        let a = ring(nd, 48.5, 9.0, 48.51, 9.01, 1);
        ways.push((15, closed(&a), T::new()));
        rels.push((14, vec![(w, 888_888, "outer"), (w, 15, "outer")], mp("missing way")));
        // No member ways.
        rels.push((15, vec![(n, a[0], "label")], tags(&[("admin_level", "8"), ("name", "no ways")])));
        // postal_code; addr:postcode with a way twice; shared ways and a
        // relation member.
        let a = ring(nd, 48.6, 9.0, 48.61, 9.01, 1);
        ways.push((16, closed(&a), T::new()));
        rels.push((16, vec![(w, 16, "outer")], tags(&[("postal_code", "12345")])));
        rels.push((17, vec![(w, 10, "outer"), (w, 10, "outer"), (w, 16, "outer")], tags(&[("addr:postcode", "54321")])));
        rels.push((18, vec![(w, 11, ""), (w, 12, ""), (r, 10, "subarea")], tags(&[("admin_level", "6"), ("name", "shares ways")])));
        // A key of the rules, but no candidate.
        rels.push((19, vec![(w, 10, "outer")], tags(&[("type", "multipolygon")])));
        // An outer ring with two holes.
        let o = ring(nd, 48.7, 9.0, 48.8, 9.1, 2);
        let i1 = ring(nd, 48.72, 9.02, 48.74, 9.04, 1);
        let i2 = ring(nd, 48.76, 9.06, 48.78, 9.08, 1);
        ways.push((20, closed(&o), T::new()));
        ways.push((21, closed(&i1), T::new()));
        ways.push((22, closed(&i2), tags(&[("natural", "water")])));
        rels.push((20, vec![(w, 20, "outer"), (w, 21, "inner"), (w, 22, "inner")], mp("holes")));
        // A way of one node beside a closed one.
        let a = ring(nd, 48.9, 9.0, 48.91, 9.01, 1);
        ways.push((23, vec![a[0]], T::new()));
        ways.push((24, closed(&a), T::new()));
        rels.push((21, vec![(w, 23, "outer"), (w, 24, "outer")], tags(&[("type", "boundary"), ("name", "one node")])));
        // Large, over many tiles.
        let a = ring(nd, 45.0, 5.0, 55.0, 15.0, 20);
        ways.push((25, closed(&a), T::new()));
        rels.push((22, vec![(w, 25, "outer")], tags(&[("admin_level", "2"), ("name", "large")])));
        // At the antimeridian, and near the pole.
        let e = ring(nd, -17.0, 179.5, -16.0, 179.99, 1);
        let west = ring(nd, -17.0, -179.99, -16.0, -179.5, 1);
        ways.push((26, closed(&e), T::new()));
        ways.push((27, closed(&west), T::new()));
        rels.push((23, vec![(w, 26, "outer")], mp("east")));
        rels.push((24, vec![(w, 27, "outer"), (w, 26, "outer")], mp("both sides")));
        let a = ring(nd, 84.0, -10.0, 85.0, 10.0, 1);
        ways.push((28, closed(&a), T::new()));
        rels.push((25, vec![(w, 28, "outer")], mp("north")));
        // A bowtie, two rings that touch, a ring of one point.
        let (p, q, s, t) = (node(nd, 49.0, 9.0), node(nd, 49.01, 9.01), node(nd, 49.0, 9.01), node(nd, 49.01, 9.0));
        ways.push((29, vec![p, q, s, t, p], T::new()));
        rels.push((26, vec![(w, 29, "outer")], mp("bowtie")));
        let (a, b) = (ring(nd, 49.1, 9.0, 49.11, 9.01, 1), ring(nd, 49.1, 9.01, 49.11, 9.02, 1));
        ways.push((30, closed(&a), T::new()));
        ways.push((31, closed(&b), T::new()));
        rels.push((27, vec![(w, 30, "outer"), (w, 31, "outer")], mp("touching")));
        let p = node(nd, 49.2, 9.0);
        ways.push((32, vec![p, p, p], T::new()));
        rels.push((28, vec![(w, 32, "outer")], mp("degenerate")));
        // A relation of relations, not a candidate.
        rels.push((40, vec![(r, 10, ""), (r, 11, ""), (n, 101, "label")], tags(&[("type", "collection")])));
        if unsorted {
            let l = rels.len();
            rels.swap(l - 2, l - 1);
        }

        let mut out = Vec::new();
        for &(id, lat, lon) in &nodes {
            let t = if id % 9 == 0 { tags(&[("amenity", "bench"), ("name", &format!("Bank {id}"))]) } else { T::new() };
            out.push(E::N { id, lat, lon, tags: t, meta: meta(id) });
        }
        // More nodes: gaps within and across groups of 256 ids, extreme
        // positions, many and long tags, empty values.
        let mut id = 1_000i64;
        for i in 0..3_000i64 {
            id += [1, 1, 2, 7, 255, 256, 1_000][(i % 7) as usize];
            let (lat, lon) = match i % 9 {
                0 => (90.0, 180.0),
                1 => (-90.0, -180.0),
                2 => (0.0, 0.0),
                _ => (-80.0 + (i * 37 % 1600) as f64 / 10.0, -170.0 + (i * 53 % 3400) as f64 / 10.0),
            };
            let t = match i % 50 {
                0 => (0..40).map(|k| (format!("key{k:03}"), format!("value {k} ").repeat(k % 7))).collect(),
                1 => tags(&[("note", &"x".repeat(255)), ("description", &"äöü".repeat(85)), ("empty", "")]),
                k if k % 3 == 0 => tags(&[("highway", "crossing"), ("name", "Hauptstraße")]),
                _ => T::new(),
            };
            out.push(E::N { id, lat, lon, tags: t, meta: meta(i) });
        }
        // Ids up to just below the node store's limit.
        let top = (1i64 << 40) - 600;
        for k in 0..100 {
            out.push(E::N { id: top + 3 * k, lat: 47.0, lon: 8.0 + k as f64 / 1000.0, tags: T::new(), meta: meta(k) });
        }
        if big {
            out.push(E::N { id: (1 << 40) + 5, lat: 47.0, lon: 8.0, tags: T::new(), meta: meta(1) });
        }
        // The ways of the areas, then highways over the other nodes.
        let others: Vec<i64> = out.iter().filter_map(|e| if let E::N { id, .. } = e { (*id > 1_000).then_some(*id) } else { None }).collect();
        for (k, (id, refs, t)) in ways.into_iter().enumerate() {
            out.push(E::W { id, refs, tags: t, meta: meta(k as i64 + 3) });
        }
        for k in 0..200i64 {
            let refs = (0..5).map(|j| others[((k * 13 + j * 29) as usize) % others.len()]).collect();
            out.push(E::W { id: 100 + k, refs, tags: tags(&[("highway", "residential")]), meta: meta(k) });
        }
        for (k, (id, members, t)) in rels.into_iter().enumerate() {
            out.push(E::R { id, members, tags: t, meta: meta(k as i64 + 1) });
        }
        out
    }

    // --- The comparison -----------------------------------------------------

    type Content = (Vec<String>, Vec<Vec<(Vec<u8>, Vec<u8>)>>);

    /// The logical content of every table but the areas (`info` included,
    /// without the commit count), and the area tables as they are stored.
    fn content(db: &Db) -> Content {
        let mut lines = Vec::new();
        db.dump_lines(&mut |l| lines.push(l)).unwrap();
        lines.retain(|l| !l.starts_with("info commits "));
        lines.sort_unstable();
        let snap = db.snapshot().unwrap();
        let tables = [Raw::Chunks(Table::Data(Kind::Area)), Raw::Chunks(Table::Meta(Kind::Area)), Raw::Ids(Kind::Area), Raw::Tags(Kind::Area), Raw::AreaBlocks];
        let areas = tables.iter().map(|&t| snap.raw_iter(t).unwrap().map(|e| e.map(|(k, v)| (k.to_vec(), v.to_vec())).unwrap()).collect()).collect();
        (lines, areas)
    }

    /// The import through temporary files (the `Loader`: the budget is far
    /// below `MIN_MEMORY`), then the base timestamps and `make_areas`, as
    /// `overpass import` does it; the number of areas made.
    fn spill(db: &Db, file: &Path, meta: bool, tmp: &Path) -> usize {
        let mut report = ImportReport::default();
        let opts = ImportOptions { tmp: Some(tmp.join("import")), memory: 16 << 20, meta, areas: true, ..ImportOptions::default() };
        import_file_with(db, file, &opts, &mut report).unwrap();
        assert!(report.areas.is_none(), "the Loader leaves the areas to make_areas");
        set_base_timestamp(db, None, &report).unwrap();
        areas::make_areas_with(db, &tmp.join("areas"), 16 << 20).unwrap().created
    }

    /// The in-memory import with the areas (`import_pbf` directly: whether
    /// the budget fits is the caller's decision, `fits`), then the base
    /// timestamps as `overpass import` sets them; the number of areas made.
    fn in_memory(db: &Db, file: &Path, meta: bool, tmp: &Path) -> Result<usize> {
        let opts = BulkOptions { tmp: tmp.to_path_buf(), memory: 1 << 30, meta, attic: false, areas: true };
        let r = import_pbf(db, file, &opts)?;
        let created = r.areas.as_ref().expect("the areas are built").created;
        let report = ImportReport { elements: r.elements, max_timestamp: r.max_timestamp, replication: Some(r.header), areas: r.areas, ..ImportReport::default() };
        set_base_timestamp(db, None, &report)?;
        Ok(created)
    }

    /// A small sorted file imported in memory gives the same element tables
    /// (logically) and the same area tables (byte for byte) as the import
    /// through temporary files followed by `make_areas`, with and without
    /// meta data. With a node id beyond the node store, or with relations out
    /// of order, the in-memory import gives up and asks for the other path
    /// (`take_fallback`), which then fills the emptied database.
    #[test]
    fn in_memory_import_matches_loader_and_make_areas() {
        // All threads and the pool busy: not beside the tests that time
        // sections on the pool.
        let _one = crate::exec::tests::pool_test();
        // The global pool starts here, as `exec` starts it, not on a thread
        // of the area build (nice 19), whose priority its threads would keep
        // for the tests after this one.
        let _ = rayon::ThreadPoolBuilder::new().num_threads(crate::exec::threads()).build_global();
        let dir = test_dir("cmp");
        for (name, big, unsorted) in [("plain", false, false), ("big", true, false), ("unsorted", false, true)] {
            let file = dir.join(format!("{name}.osm.pbf"));
            std::fs::write(&file, pbf(&data(big, unsorted), 700)).unwrap();
            let metas: &[bool] = if name == "plain" { &[true, false] } else { &[true] };
            for &meta in metas {
                let case = dir.join(format!("{name}-{meta}"));
                let want_db = Db::open(&case.join("spill")).unwrap();
                let created = spill(&want_db, &file, meta, &case.join("tmp-spill"));
                let (want, want_areas) = content(&want_db);
                drop(want_db);
                assert!(want.iter().any(|l| l == "info osm_base 2023-11-14T22:13:20Z"), "{name}");
                assert!(want.iter().any(|l| l == "info area_base 2023-11-14T22:13:20Z"), "{name}");
                assert!(created >= 10, "{name}: {created} areas");
                // Areas have no meta data: a_meta stays empty.
                assert!(want_areas.iter().enumerate().all(|(i, t)| (i == 1) == t.is_empty()), "{name}: area tables {:?}", want_areas.iter().map(Vec::len).collect::<Vec<_>>());

                let db = Db::open(&case.join("mem")).unwrap();
                match in_memory(&db, &file, meta, &case.join("tmp-mem")) {
                    Ok(n) => {
                        assert!(!big && !unsorted, "{name}: imported in memory");
                        assert_eq!(n, created, "{name} meta={meta}");
                    }
                    Err(e) => {
                        assert!(big || unsorted, "{name}: {e:#}");
                        assert!(take_fallback(), "{name}: {e:#}");
                        db.clear_all().unwrap();
                        assert_eq!(spill(&db, &file, meta, &case.join("tmp-mem")), created, "{name}");
                    }
                }
                assert!(!take_fallback(), "{name}");
                let (got, got_areas) = content(&db);
                drop(db);
                assert!(!case.join("mem").join("import-running").exists(), "{name}");
                assert_eq!(got.len(), want.len(), "{name} meta={meta}");
                for (g, w) in got.iter().zip(&want) {
                    assert_eq!(g, w, "{name} meta={meta}");
                }
                assert!(got_areas == want_areas, "{name} meta={meta}: the area tables differ");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
