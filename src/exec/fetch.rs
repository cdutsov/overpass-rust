//! Element retrieval on top of a database snapshot, with per-query caches.
//!
//! Chunk values are collected from LMDB sequentially (cursor operations are
//! cheap pointer walks over the memory map) and decoded in parallel.

use super::filter::TagFilter;
use rayon::prelude::*;
use crate::geo::{Cell, CodeRange, Pt, Rect, arc_bulge, level_ranges, level_ranges_many, loose_ranges, merge_ranges, tile_ranges, MAX_LEVEL};
use crate::model::*;
use crate::store::codec::{self, Pick};
use crate::store::{Index, Kind, Snapshot, Scan};
use crate::update::Stored;
use anyhow::Result;
use rustc_hash::{FxHashMap, FxHashSet};
use std::cell::{Cell as TimeCell, RefCell};

/// Chunks below this count are decoded on the calling thread.
const PAR_THRESHOLD: usize = 8;

/// Threads of a tag index scan over a key with many values: they mostly
/// wait for the disk.
const SCAN_THREADS: usize = 8;

/// Values of a key above which its tag index scan runs on `SCAN_THREADS`
/// threads (`tag_candidates_par`).
fn par_scan_values() -> usize {
    #[cfg(test)]
    if let Some(n) = PAR_SCAN_VALUES.get() {
        return n;
    }
    20_000
}

#[cfg(test)]
thread_local! {
    pub static PAR_SCAN_VALUES: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    pub static PAR_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Node reads that took chunks by way boxes (`Fetch::dense_work`).
    pub static DENSE_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// `Fetch::cells_near` reads the chunk heads whatever the counts.
    pub static REGION_ALWAYS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Where `Fetch::bounded` reads: the elements stored in cell ranges, or
/// those at known (cell, id) positions.
pub enum Source<'a> {
    Ranges(&'a [CodeRange]),
    At(Vec<(Cell, Id)>),
}

pub struct Fetch<'s> {
    pub snap: &'s Snapshot<'s>,
    pos_cache: RefCell<FxHashMap<Id, Option<Pt>>>,
    /// The DB areas of the last `(area)` clause, by their ids (`Engine::area_ctx`).
    pub(super) area_db: RefCell<Option<(Vec<Id>, std::sync::Arc<super::area::AreaDb>)>>,
    user_cache: RefCell<FxHashMap<u32, Option<String>>>,
    pub limits: Limits,
    /// The time data is read at; `NOW` for current data.
    time: TimeCell<Stamp>,
    read_history: TimeCell<bool>,
    /// Meta data of the attic states read so far.
    attic_meta: RefCell<FxHashMap<(Kind, Id, Stamp), Meta>>,
    /// Cells of ways and relations from the id index (`Fetch::cells_of`).
    cells: RefCell<FxHashMap<(Kind, Id), Cell>>,
    /// Bytes the memory estimate holds for `cells` (`Fetch::cache_cells`).
    cells_bytes: TimeCell<u64>,
}

/// The C++ error for a date on a database without attic data.
pub const NO_ATTIC: &str = "Tried to use museum file but no museum files available on this instance.";

/// Error raised when a query exceeds its time budget or is cancelled; the
/// engine turns it into the C++ message naming the current statement.
#[derive(Debug)]
pub struct Interrupted;

impl std::fmt::Display for Interrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("query interrupted")
    }
}
impl std::error::Error for Interrupted {}

/// Error raised when the elements decoded by the running statement, added to
/// the stored sets, exceed the query's memory limits. C++ checks its set
/// sizes while a statement collects data (`Resource_Manager::health_check`)
/// and runs under an address-space limit; without this check one statement
/// could decode the whole database before the size check at its end.
#[derive(Debug)]
pub struct OutOfMemory {
    /// The C++ counted size (`maxsize`) was exceeded, not the memory estimate.
    pub counted: bool,
    pub counted_size: u64,
}

impl std::fmt::Display for OutOfMemory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("query out of memory")
    }
}
impl std::error::Error for OutOfMemory {}

/// Memory accounting of one query, shared by the decoding threads. The
/// engine sets the base (the stored sets) after every statement; decoding
/// adds what it produces.
#[derive(Default)]
pub struct MemBudget {
    pub counted: std::sync::atomic::AtomicU64,
    pub bytes: std::sync::atomic::AtomicU64,
    pub max_counted: std::sync::atomic::AtomicU64,
    pub max_bytes: std::sync::atomic::AtomicU64,
    /// Bytes of the per-query caches (`keep`), part of `bytes` across resets.
    pub kept: std::sync::atomic::AtomicU64,
}

impl MemBudget {
    pub fn new(max_counted: u64, max_bytes: u64) -> MemBudget {
        let b = MemBudget::default();
        b.max_counted.store(max_counted, std::sync::atomic::Ordering::Relaxed);
        b.max_bytes.store(max_bytes, std::sync::atomic::Ordering::Relaxed);
        b
    }

    /// Reset the base to the size of the stored sets (plus the caches).
    pub fn reset(&self, counted: u64, bytes: u64) {
        use std::sync::atomic::Ordering::Relaxed;
        self.counted.store(counted, Relaxed);
        self.bytes.store(bytes.saturating_add(self.kept.load(Relaxed)), Relaxed);
    }

    /// Count `bytes` more of a per-query cache, which stays counted until
    /// `unkeep`, also across statements. False, and nothing counted, when
    /// the estimate has no room for them: the cache then does not grow (a
    /// cache never makes a query fail).
    pub fn keep(&self, bytes: u64) -> bool {
        if !self.has_room(bytes) {
            return false;
        }
        self.rekeep(0, bytes);
        true
    }

    /// Whether `bytes` more fit in the memory estimate.
    pub fn has_room(&self, bytes: u64) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        self.bytes.load(Relaxed).saturating_add(bytes) <= self.max_bytes.load(Relaxed)
    }

    /// A cache counted with `was` bytes now holds `now` (after `has_room`).
    pub fn rekeep(&self, was: u64, now: u64) {
        use std::sync::atomic::Ordering::Relaxed;
        if now > was {
            self.bytes.fetch_add(now - was, Relaxed);
            self.kept.fetch_add(now - was, Relaxed);
        } else if was > now {
            self.unkeep(was - now);
        }
    }

    /// A cache gave `bytes` back.
    pub fn unkeep(&self, bytes: u64) {
        use std::sync::atomic::Ordering::Relaxed;
        let mut cur = self.kept.load(Relaxed);
        while let Err(now) = self.kept.compare_exchange_weak(cur, cur.saturating_sub(bytes), Relaxed, Relaxed) {
            cur = now;
        }
        self.release(bytes);
    }

    /// Account for newly decoded elements; fails when the memory estimate
    /// passes its limit. The counted size (`maxsize`) is only tracked here:
    /// decoded candidates may still fail later filters, and C++ counts the
    /// filtered set, so the engine checks `maxsize` when the statement ends.
    pub fn add(&self, counted: u64, bytes: u64) -> Result<()> {
        use std::sync::atomic::Ordering::Relaxed;
        let c = self.counted.fetch_add(counted, Relaxed) + counted;
        let b = self.bytes.fetch_add(bytes, Relaxed) + bytes;
        if b > self.max_bytes.load(Relaxed) {
            return Err(OutOfMemory { counted: false, counted_size: c }.into());
        }
        Ok(())
    }

    /// Take bytes off the memory estimate that `add` counted for data
    /// since dropped (lists of an evaluator).
    pub fn release(&self, bytes: u64) {
        use std::sync::atomic::Ordering::Relaxed;
        let mut cur = self.bytes.load(Relaxed);
        while let Err(now) = self.bytes.compare_exchange_weak(cur, cur.saturating_sub(bytes), Relaxed, Relaxed) {
            cur = now;
        }
    }
}

/// Size of a decoded element for the memory limits: the C++ counted size
/// (without the per-index-bucket share) and an estimate of the heap bytes.
pub trait MemSize {
    fn mem_size(&self) -> (u64, u64);
}

pub fn tags_bytes(t: &Tags) -> u64 {
    t.iter().map(|(k, v)| (k.len() + v.len() + 48) as u64).sum()
}

impl<T: MemSize> MemSize for (T, Meta) {
    fn mem_size(&self) -> (u64, u64) {
        self.0.mem_size()
    }
}

impl MemSize for Node {
    fn mem_size(&self) -> (u64, u64) {
        (8, std::mem::size_of::<Node>() as u64 + tags_bytes(&self.tags))
    }
}

/// A node position read for way geometry; counted as the untagged node
/// it is read from.
struct NodePos {
    id: Id,
    pos: Pt,
}

impl MemSize for NodePos {
    fn mem_size(&self) -> (u64, u64) {
        (8, std::mem::size_of::<Node>() as u64)
    }
}

/// The place of an element read from a chunk head (`Fetch::cells_near`).
struct CellKey(Cell, Id);

/// Not counted, as the id index lookup it stands for: the memory limit is
/// then passed by the same queries on both paths.
impl MemSize for CellKey {
    fn mem_size(&self) -> (u64, u64) {
        (0, 0)
    }
}

impl MemSize for Way {
    fn mem_size(&self) -> (u64, u64) {
        (128, std::mem::size_of::<Way>() as u64 + 8 * self.nodes.len() as u64 + tags_bytes(&self.tags))
    }
}

impl MemSize for Area {
    fn mem_size(&self) -> (u64, u64) {
        (128, std::mem::size_of::<Area>() as u64 + 4 * self.used.len() as u64 + tags_bytes(&self.tags))
    }
}

impl MemSize for Relation {
    fn mem_size(&self) -> (u64, u64) {
        (192, std::mem::size_of::<Relation>() as u64 + self.members.iter().map(|m| std::mem::size_of::<Member>() as u64 + m.role.len() as u64).sum::<u64>() + tags_bytes(&self.tags))
    }
}

/// Deadline, cancellation flag and memory budget, checked inside long loops.
#[derive(Clone, Default)]
pub struct Limits {
    pub deadline: Option<std::time::Instant>,
    pub cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    pub mem: Option<std::sync::Arc<MemBudget>>,
}

impl Limits {
    #[inline]
    pub fn expired(&self) -> bool {
        self.deadline.is_some_and(|d| std::time::Instant::now() > d) || self.cancel.as_ref().is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed))
    }

    pub fn check(&self) -> Result<()> {
        if self.expired() { Err(Interrupted.into()) } else { Ok(()) }
    }

    /// Account for decoded elements against the memory budget.
    pub fn account<T: MemSize>(&self, elems: &[T]) -> Result<()> {
        let Some(m) = &self.mem else { return Ok(()) };
        let (mut c, mut b) = (0u64, 0u64);
        for e in elems {
            let (ec, eb) = e.mem_size();
            c += ec;
            b += eb;
        }
        m.add(c, b)
    }
}

/// Gives back, when dropped, what was counted against the memory estimate
/// since it was made (`Limits::mem_scope`).
pub struct MemScope {
    mem: Option<std::sync::Arc<MemBudget>>,
    mark: u64,
    /// `MemBudget::kept` at `mark`: what the caches took or gave back
    /// within the scope stays counted.
    kept: u64,
}

impl Drop for MemScope {
    fn drop(&mut self) {
        if let Some(m) = &self.mem {
            use std::sync::atomic::Ordering::Relaxed;
            m.bytes.fetch_min(self.mark.saturating_add(m.kept.load(Relaxed)).saturating_sub(self.kept), Relaxed);
        }
    }
}

impl Limits {
    /// For lookups whose results are dropped before the statement ends
    /// (the vertices of a batch of ways for a geometry test or a print
    /// window): the memory estimate returns to its present value when the
    /// scope is dropped. Without it every decoded node stays counted (64
    /// bytes) until the statement ends, and a statement that looks at the
    /// geometry of 3 x 10^6 ways runs out of the 2 GiB of the default
    /// `maxsize` while it holds a few MB.
    pub fn mem_scope(&self) -> MemScope {
        use std::sync::atomic::Ordering::Relaxed;
        MemScope { mark: self.mem.as_ref().map_or(0, |m| m.bytes.load(Relaxed)), kept: self.mem.as_ref().map_or(0, |m| m.kept.load(Relaxed)), mem: self.mem.clone() }
    }

    /// Counts `bytes` of lists held while elements are read (the id lists
    /// of a dense read) until the guard is dropped. None, and nothing
    /// counted, when the estimate has no room for them: the caller takes a
    /// path without the lists.
    pub fn hold(&self, bytes: u64) -> Option<MemHold> {
        match &self.mem {
            Some(m) if !m.keep(bytes) => None,
            m => Some(MemHold { mem: m.clone(), bytes }),
        }
    }
}

/// Bytes counted by `Limits::hold`, given back when dropped.
pub struct MemHold {
    mem: Option<std::sync::Arc<MemBudget>>,
    bytes: u64,
}

impl Drop for MemHold {
    fn drop(&mut self) {
        if let Some(m) = &self.mem {
            m.unkeep(self.bytes);
        }
    }
}

/// Bytes of one candidate pair of a tag index read.
const PAIR_BYTES: u64 = std::mem::size_of::<(Cell, Id)>() as u64;

impl Limits {
    /// Account for candidate pairs of a tag index read against the memory
    /// budget: their list is held while the elements are decoded, and a
    /// key alone can list most elements of the planet.
    fn account_pairs(&self, n: usize) -> Result<()> {
        match &self.mem {
            Some(m) => m.add(0, n as u64 * PAIR_BYTES),
            None => Ok(()),
        }
    }

    /// Candidate pairs the memory budget has room for.
    fn pairs_room(&self) -> usize {
        use std::sync::atomic::Ordering::Relaxed;
        match &self.mem {
            Some(m) => (m.max_bytes.load(Relaxed).saturating_sub(m.bytes.load(Relaxed)) / PAIR_BYTES) as usize,
            None => usize::MAX,
        }
    }
}

thread_local! {
    /// Limits of the query running on this thread, for code without access
    /// to the engine (geometry algorithms).
    static THREAD_LIMITS: std::cell::RefCell<Limits> = std::cell::RefCell::new(Limits::default());
}

/// Install the limits of the query that runs on this thread.
pub fn set_thread_limits(l: Limits) {
    THREAD_LIMITS.with(|t| *t.borrow_mut() = l);
}

/// Whether the query running on this thread is out of time or cancelled.
/// Long computations stop early; the engine reports the timeout afterwards.
pub fn thread_expired() -> bool {
    THREAD_LIMITS.with(|t| t.borrow().expired())
}

/// Count bytes that a geometry algorithm holds for the query running on
/// this thread. False when the query is past its memory limit: the
/// algorithm stops, and the evaluator reports the limit afterwards.
pub fn thread_hold(bytes: u64) -> bool {
    THREAD_LIMITS.with(|t| match &t.borrow().mem {
        Some(m) => m.add(0, bytes).is_ok(),
        None => true,
    })
}

/// The keys an element has when it passes all of the filters.
pub fn required_keys<'a>(filters: impl IntoIterator<Item = &'a TagFilter>) -> Vec<&'a str> {
    filters
        .into_iter()
        .filter_map(|f| match f {
            TagFilter::HasKey(k) | TagFilter::Eq(k, _) | TagFilter::Regex { key: k, neg: false, .. } => Some(k.as_str()),
            _ => None,
        })
        .collect()
}

/// Entries kept in the node position cache before it is reset.
const POS_CACHE_LIMIT: usize = 8_000_000;

/// Entries of the cell cache above which it starts anew (`Fetch::cells_of`);
/// a lookup of more ids is not kept.
const CELL_CACHE_LIMIT: usize = 1_000_000;

/// Id index buckets per chunk of the region from which `cells_near` reads
/// the chunk heads of the region instead of the id index: a bucket search
/// costs about a microsecond, a way chunk head of 4 KiB with its lz4 a few
/// (16 on 16 KiB chunks; serial serve A/B on 4 KiB chunks: 8).
const REGION_BUCKETS_PER_CHUNK: usize = 8;

/// Fewer wanted nodes than this are read by the id index only (`nodes_near`).
const DENSE_MIN: usize = 512;

/// Ways whose box spans more level-16 tiles than this credit none of them
/// (`dense_work`): their nodes lie along a line through few of them.
const DENSE_TILES: u64 = 16;

/// Wanted nodes per chunk from which a run of tiles is read whole (16 on
/// 16 KiB chunks; on 4 KiB chunks 4-8 measured alike, 4 a little slower).
const DENSE_PER_CHUNK: f32 = 6.0;

/// Ways whose box spans more tiles than DENSE_TILES, up to this many, put
/// their wanted nodes into the lists of the runs read whole that their box
/// meets (`dense_work`).
const LIST_TILES: u64 = 256;

pub use crate::geo::cell_in_ranges;


/// Cell ranges where elements of a kind intersecting the rectangles may be stored.
/// Many rectangles (the tiles of an area) are joined into rows and walked
/// together (`level_ranges_many`).
pub fn ranges_for(kind: Kind, rects: &[Rect]) -> Vec<CodeRange> {
    if rects.len() > 32 {
        return ranges_for_many(kind, rects);
    }
    let mut r = Vec::new();
    for rect in rects {
        match kind {
            Kind::Node => r.extend(tile_ranges(rect)),
            _ => r.extend(loose_ranges(rect)),
        }
    }
    merge_ranges(r)
}

/// `ranges_for` as it works for many rectangles, whatever their number:
/// joined into rows and walked together. The tiles of an area and the
/// same tiles joined into rows beforehand give the same ranges.
pub fn ranges_for_many(kind: Kind, rects: &[Rect]) -> Vec<CodeRange> {
    let rows = join_rows(tile_runs(rects));
    merge_ranges(match kind {
        Kind::Node => level_ranges_many(MAX_LEVEL, &rows, false),
        _ => (0..=MAX_LEVEL).flat_map(|level| level_ranges_many(level, &rows, true)).collect(),
    })
}

/// `ranges_for(kind, rects)` where the elements that pass a clause read with
/// `ranges_for(kind, near)` lie, for a clause beside it
/// (`query::narrow_ranges`): at each level only the parts of `rects` within
/// two cells of `near`. The extent of a cell (`Cell::loose_rect`, two cells
/// wide and high) that meets `near` lies there, so such a cell is in these
/// ranges when its extent meets `rects`, as in `ranges_for(kind, rects)`;
/// the cells further away hold nothing that passes the clause of `near`.
/// For nodes the parts of `rects` within `near`, where a node that passes
/// both lies. More than 4 rectangles in
/// `near` count as their bounding box. The ranges of all of Russia took
/// 26 ms (ways) to narrow those of a box along its north coast.
pub fn ranges_near(kind: Kind, rects: &[Rect], near: &[Rect]) -> Vec<CodeRange> {
    let near: Vec<Rect> = if near.len() <= 4 {
        near.to_vec()
    } else {
        let mut b = Rect::EMPTY;
        near.iter().for_each(|r| b.union(r));
        vec![b]
    };
    let within = |m: u32| -> Vec<Rect> {
        let windows: Vec<Rect> = near.iter().filter(|w| !w.is_empty()).map(|w| w.grow(m)).collect();
        rects.iter().flat_map(|r| windows.iter().filter_map(move |w| r.clip(w))).collect()
    };
    match kind {
        Kind::Node => ranges_for(kind, &within(0)),
        _ => merge_ranges(
            (0..=MAX_LEVEL)
                .flat_map(|level| {
                    let m = (2u64 << (32 - level as u32)).min(u32::MAX as u64) as u32;
                    let part = within(m);
                    let part = if part.len() > 32 { join_rows(tile_runs(&part)) } else { part };
                    level_ranges_many(level, &part, true)
                })
                .collect(),
        ),
    }
}

/// Cell ranges where ways or relations whose great-circle edges may meet
/// the rectangles are stored (`around`, implicit areas): as `ranges_for`,
/// with the rectangles grown north and south at each level by the bulge of
/// an edge one cell wide (`arc_bulge`), as a cell holds boxes at most one
/// cell wide. Nodes as `ranges_for`.
pub fn arc_ranges(kind: Kind, rects: &[Rect]) -> Vec<CodeRange> {
    if kind == Kind::Node {
        return ranges_for(kind, rects);
    }
    let mut r = Vec::new();
    if rects.len() > 32 {
        let rows = join_rows(tile_runs(rects));
        for level in 0..=MAX_LEVEL {
            let m = arc_bulge(1u64 << (32 - level as u32));
            let grown: Vec<Rect> = rows.iter().map(|rect| rect.grow_lat(m)).collect();
            r.extend(level_ranges_many(level, &grown, true));
        }
        return merge_ranges(r);
    }
    for level in 0..=MAX_LEVEL {
        let m = arc_bulge(1u64 << (32 - level as u32));
        for rect in rects {
            r.extend(level_ranges(level, &rect.grow_lat(m), true));
        }
    }
    merge_ranges(r)
}

/// The rectangles with those of one row (same south and north edge) that
/// touch or overlap joined: the tiles of an area become a few runs a row.
fn join_rows(mut rects: Vec<Rect>) -> Vec<Rect> {
    rects.sort_unstable_by_key(|r| (r.y0, r.y1, r.x0));
    let mut out: Vec<Rect> = Vec::with_capacity(rects.len());
    for r in rects {
        if let Some(l) = out.last_mut() {
            if l.y0 == r.y0 && l.y1 == r.y1 && r.x0 <= l.x1.saturating_add(1) {
                l.x1 = l.x1.max(r.x1);
                continue;
            }
        }
        out.push(r);
    }
    out
}

/// The rectangles with the small ones (up to 64 level-16 tiles) replaced
/// by the tiles they touch, adjacent tiles of a row joined (up to 128):
/// the same cells at every level, since a cell holds whole tiles, from
/// far fewer rectangles when many share tiles (an `around` source of many
/// points and segments). Larger rectangles are kept, and all of them when
/// the small ones touch more than 2^20 tiles.
pub fn tile_runs(rects: &[Rect]) -> Vec<Rect> {
    const SMALL: u64 = 64;
    const MAX_TILES: u64 = 1 << 20;
    const MAX_RUN: u32 = 128;
    let rects: Vec<&Rect> = rects.iter().filter(|r| !r.is_empty()).collect();
    let tiles_of = |r: &Rect| ((r.y1 >> 16) - (r.y0 >> 16) + 1) as u64 * ((r.x1 >> 16) - (r.x0 >> 16) + 1) as u64;
    if rects.iter().map(|r| tiles_of(r)).filter(|n| *n <= SMALL).sum::<u64>() > MAX_TILES {
        return rects.into_iter().copied().collect();
    }
    let mut out = Vec::new();
    let mut tiles: Vec<(u32, u32)> = Vec::new();
    for r in rects {
        if tiles_of(r) > SMALL {
            out.push(*r);
            continue;
        }
        for ty in r.y0 >> 16..=r.y1 >> 16 {
            tiles.extend((r.x0 >> 16..=r.x1 >> 16).map(|tx| (ty, tx)));
        }
    }
    tiles.sort_unstable();
    tiles.dedup();
    let mut i = 0;
    while i < tiles.len() {
        let (ty, tx0) = tiles[i];
        let mut tx1 = tx0;
        i += 1;
        while i < tiles.len() && tiles[i] == (ty, tx1 + 1) && tx1 - tx0 + 1 < MAX_RUN {
            tx1 += 1;
            i += 1;
        }
        out.push(Rect { y0: ty << 16, x0: tx0 << 16, y1: (ty << 16) | 0xffff, x1: (tx1 << 16) | 0xffff });
    }
    out
}

/// Bytes of chunks requested from the kernel ahead of decoding at a time.
/// At most two batches are ahead: pages requested much earlier than they
/// are decoded could be evicted again in a container short of memory.
const PREFETCH_BATCH: usize = 64 << 20;

/// Asks the kernel to read the pages of these chunks in the background
/// (madvise WILLNEED). The database is mapped without read-ahead, so a
/// chunk that is not in the page cache costs one synchronous 4 KiB read per
/// page when it is decoded; a query decoding chunks on one thread (busy
/// server) then waits for each read in turn. With the hint the reads of a
/// batch overlap. Chunks less than 64 KiB apart are joined into one call;
/// pages that are cached cost a page cache lookup.
fn prefetch<'a>(slices: impl Iterator<Item = &'a [u8]>) {
    unsafe extern "C" {
        fn madvise(addr: *mut std::ffi::c_void, len: usize, advice: i32) -> i32;
    }
    const MADV_WILLNEED: i32 = 3;
    const PAGE: usize = 4096;
    const GAP: usize = 16 * PAGE;
    let mut spans: Vec<(usize, usize)> = slices.filter(|s| s.len() >= PAGE).map(|s| (s.as_ptr() as usize & !(PAGE - 1), s.as_ptr() as usize + s.len())).collect();
    if spans.is_empty() {
        return;
    }
    spans.sort_unstable();
    // The hint only starts reads: a failure changes nothing but the speed.
    let flush = |(a, b): (usize, usize)| unsafe {
        madvise(a as *mut std::ffi::c_void, b - a, MADV_WILLNEED);
    };
    let mut cur = spans[0];
    for &(a, b) in &spans[1..] {
        if a <= cur.1 + GAP {
            cur.1 = cur.1.max(b);
        } else {
            flush(cur);
            cur = (a, b);
        }
    }
    flush(cur);
}

/// `par_flat_map` over database chunks in batches of about PREFETCH_BATCH
/// bytes: the pages of the next batch are requested while the current one
/// is decoded.
fn decode_chunks<I: Sync, T: Send + MemSize>(limits: &Limits, items: &[I], bytes: impl Fn(&I) -> &[u8], f: impl Fn(&I) -> Result<Vec<T>> + Sync + Send) -> Result<Vec<T>> {
    let mut batches: Vec<&[I]> = Vec::new();
    let (mut start, mut size) = (0, 0);
    for (i, it) in items.iter().enumerate() {
        size += bytes(it).len();
        if size >= PREFETCH_BATCH {
            batches.push(&items[start..=i]);
            (start, size) = (i + 1, 0);
        }
    }
    if start < items.len() {
        batches.push(&items[start..]);
    }
    let Some(first) = batches.first() else { return Ok(Vec::new()) };
    prefetch(first.iter().map(&bytes));
    if batches.len() == 1 {
        return par_flat_map(limits, items, f);
    }
    let mut out = Vec::new();
    for (k, batch) in batches.iter().enumerate() {
        if let Some(next) = batches.get(k + 1) {
            prefetch(next.iter().map(&bytes));
        }
        out.extend(par_flat_map(limits, batch, &f)?);
    }
    Ok(out)
}

/// Decode work items, in parallel when there are many (`par_run`). Stops
/// early when the query runs out of time.
fn par_flat_map<I: Sync, T: Send + MemSize>(limits: &Limits, items: &[I], f: impl Fn(&I) -> Result<Vec<T>> + Sync + Send) -> Result<Vec<T>> {
    let mut out = Vec::new();
    let parts = super::par_parts(items, PAR_THRESHOLD, &|it| -> Result<Vec<T>> {
        limits.check()?;
        let es = f(it)?;
        limits.account(&es)?;
        Ok(es)
    }, |es| {
        out.extend(es);
        Ok(())
    })?;
    // the parts of the pool in one reservation: growing the vector part by
    // part copies it and holds up to twice its size meanwhile
    out.reserve_exact(parts.iter().flatten().map(Vec::len).sum());
    for es in parts.into_iter().flatten() {
        out.extend(es);
    }
    Ok(out)
}

/// Pairs of bytes one of which every value that a regex matches holds side
/// by side: the first two bytes of each match (the prefixes of the pattern
/// cut to two bytes; a case-insensitive pattern has a few spellings of
/// them). A scan of the values of a key asks this first: most values hold
/// none of the pairs and are passed over without the UTF-8 check and the
/// regex, which were half of the time of a scan of all names. None when
/// the pattern tells no such pairs (a match may start with anything, or be
/// shorter than two bytes).
struct FirstPairs(Box<[u64; 1024]>);

impl FirstPairs {
    fn of(re: &super::filter::Ere) -> Option<FirstPairs> {
        use regex_syntax::hir::literal::{ExtractKind, Extractor};
        // the parser of `filter::required_literals`
        let hir = regex_syntax::ParserBuilder::new().dot_matches_new_line(true).build().parse(re.as_str()).ok()?;
        let seq = Extractor::new().kind(ExtractKind::Prefix).limit_literal_len(2).extract(&hir);
        let lits = seq.literals()?;
        // Substitutes of word-difference characters (lead byte F1) are not
        // in values (as in `required_literals`).
        if lits.is_empty() || lits.iter().any(|l| l.len() < 2 || l.as_bytes().contains(&0xF1)) {
            return None;
        }
        let mut bits = Box::new([0u64; 1024]);
        for l in lits {
            let b = l.as_bytes();
            let i = (b[0] as usize) << 8 | b[1] as usize;
            bits[i >> 6] |= 1 << (i & 63);
        }
        Some(FirstPairs(bits))
    }

    #[inline]
    fn may_match(&self, v: &[u8]) -> bool {
        v.windows(2).any(|w| {
            let i = (w[0] as usize) << 8 | w[1] as usize;
            self.0[i >> 6] >> (i & 63) & 1 == 1
        })
    }
}

/// Whether a value of the tag index passes the regex: a truncated value
/// (it holds a byte 1) is taken and tested on the element.
#[inline]
fn value_passes(re: &super::filter::Ere, pairs: Option<&FirstPairs>, val: &[u8]) -> bool {
    val.contains(&1) || (pairs.is_none_or(|p| p.may_match(val)) && std::str::from_utf8(val).is_ok_and(|s| re.is_match(s)))
}

/// The places of `elems` in the order of their (cell, id). The elements of
/// a set come sorted by id and lie in few cells compared with their number
/// (the nodes of a box in its tiles): they are counted per cell and put in
/// place, which keeps the ids of a cell in order; a cell whose ids do not
/// ascend (`out qt`) is sorted. About a quarter of the time of sorting the
/// pairs.
fn by_cell(elems: &[(Cell, Id)]) -> Vec<u32> {
    let value = |c: Cell| codec::cell_value(c);
    // group number per cell, in order of first appearance
    let mut group: FxHashMap<u64, u32> = FxHashMap::default();
    let mut cells: Vec<(u64, u32)> = Vec::new();
    let mut of: Vec<u32> = Vec::with_capacity(elems.len());
    let mut last = (u64::MAX, 0u32);
    for (c, _) in elems {
        let v = value(*c);
        if v != last.0 {
            let g = *group.entry(v).or_insert_with(|| {
                cells.push((v, 0));
                cells.len() as u32 - 1
            });
            last = (v, g);
        }
        cells[last.1 as usize].1 += 1;
        of.push(last.1);
    }
    // where the elements of each group start, the groups in cell order
    let mut by_value: Vec<u32> = (0..cells.len() as u32).collect();
    by_value.sort_unstable_by_key(|&g| cells[g as usize].0);
    let mut next: Vec<u32> = vec![0; cells.len()];
    let mut at = 0;
    for &g in &by_value {
        next[g as usize] = at;
        at += cells[g as usize].1;
    }
    let starts = next.clone();
    let mut order: Vec<u32> = vec![0; elems.len()];
    for (i, &g) in of.iter().enumerate() {
        order[next[g as usize] as usize] = i as u32;
        next[g as usize] += 1;
    }
    for (g, &s) in starts.iter().enumerate() {
        let run = &mut order[s as usize..next[g] as usize];
        if run.windows(2).any(|w| elems[w[0] as usize].1 > elems[w[1] as usize].1) {
            run.sort_unstable_by_key(|&i| elems[i as usize].1);
        }
    }
    order
}

/// The ids (sorted) that are not among `found` (ascending).
/// Heap bytes of the table of the cell cache (`Fetch::cache_cells`) that
/// holds `n` entries: a power of two of slots, 7/8 of them usable, each
/// slot the entry and a control byte.
fn cell_table_bytes(n: usize) -> u64 {
    if n == 0 {
        return 0;
    }
    (n * 8 / 7).max(4).next_power_of_two() as u64 * (std::mem::size_of::<((Kind, Id), Cell)>() as u64 + 1)
}

/// Heap bytes of the id lists of a dense read (`Fetch::dense_work`), for
/// the memory estimate.
fn lists_bytes(lists: &[Vec<Id>]) -> u64 {
    lists.iter().map(|l| (std::mem::size_of::<Vec<Id>>() + l.capacity() * std::mem::size_of::<Id>()) as u64).sum()
}

fn not_found(ids: &[Id], found: impl Iterator<Item = Id>) -> Vec<Id> {
    let mut found = found.peekable();
    let mut rest = Vec::new();
    for &id in ids {
        while found.next_if(|f| *f < id).is_some() {}
        if found.next_if_eq(&id).is_none() {
            rest.push(id);
        }
    }
    rest
}

/// Sort decoded elements by id. They come chunk by chunk in the order of
/// their (cell, id): ascending ids per cell. For nodes, up to RUNS such
/// runs are merged (the stable sort finds them: a box of a few tiles, the
/// nodes of its ways), which costs a third of sorting from scratch; more
/// of them, or more than 2^18 nodes (the merge takes a buffer of half of
/// them, which the limits do not count), are sorted in place. Ways and
/// relations are sorted in place: for elements of their size the merge
/// was slower than the unstable sort from 8 runs on. A sort in place of
/// more than CACHED elements sorts their ids with their places and then
/// moves each element once (`sort_by_cached_key`, 16 bytes per element).
fn sort_by_id<T: Stored>(v: &mut [T]) {
    const RUNS: usize = 64;
    const CACHED: usize = 1 << 14;
    let in_place = |v: &mut [T]| {
        if v.len() > CACHED {
            v.sort_by_cached_key(|e| e.id());
        } else {
            v.sort_unstable_by_key(|e| e.id());
        }
    };
    if T::KIND != Kind::Node {
        in_place(v);
        return;
    }
    let mut runs = 1;
    if v.len() <= 1 << 18 {
        for w in v.windows(2) {
            if w[1].id() < w[0].id() {
                runs += 1;
                if runs > RUNS {
                    break;
                }
            }
        }
    } else {
        runs = RUNS + 1;
    }
    if runs == 1 {
        return;
    }
    if runs <= RUNS {
        v.sort_by_key(|e| e.id());
    } else {
        in_place(v);
    }
}

impl<'s> Fetch<'s> {
    pub fn new(snap: &'s Snapshot<'s>) -> Fetch<'s> {
        Fetch {
            snap,
            area_db: RefCell::new(None),
            pos_cache: RefCell::new(FxHashMap::default()),
            user_cache: RefCell::new(FxHashMap::default()),
            limits: Limits::default(),
            time: TimeCell::new(NOW),
            read_history: TimeCell::new(false),
            attic_meta: RefCell::new(FxHashMap::default()),
            cells: RefCell::new(FxHashMap::default()),
            cells_bytes: TimeCell::new(0),
        }
    }

    /// The time data is read at.
    pub fn time(&self) -> Stamp {
        self.time.get()
    }

    /// Historical statements can leave past states in sets after returning to NOW.
    pub fn has_read_history(&self) -> bool {
        self.read_history.get()
    }

    /// Read data as of `at` from now on.
    pub fn set_time(&self, at: Stamp) {
        if at != NOW {
            self.read_history.set(true);
        }
        if at != self.time.replace(at) {
            self.pos_cache.borrow_mut().clear();
        }
    }

    /// Whether reads of `T` have to go through attic data.
    fn in_attic<T: Stored>(&self) -> Result<bool> {
        if self.time() == NOW || !T::has_history() {
            return Ok(false);
        }
        if !self.snap.has_attic()? {
            return Err(super::Abort(NO_ATTIC.to_string()).into());
        }
        Ok(true)
    }

    /// Keep the current rows that are the state of their element at the
    /// read time: they started by then and no attic state ended after it.
    fn keep_current_at<T: Stored>(&self, rows: &mut Vec<T>) -> Result<()> {
        let mut ids: Vec<Id> = rows.iter().map(|e| e.id()).collect();
        ids.sort_unstable();
        ids.dedup();
        let cells = self.snap.attic_cells(T::KIND, &ids)?;
        self.keep_current_with(rows, &cells)
    }

    /// `keep_current_at` with the attic cells of the rows known.
    fn keep_current_with<T: Stored>(&self, rows: &mut Vec<T>, cells: &[(Id, Cell, Stamp)]) -> Result<()> {
        let at = self.time();
        // Rows know their cell: no lookups in the id index, and of the meta
        // data only the time is read.
        let pairs: Vec<(Cell, Id)> = rows.iter().map(|e| (e.cell(), e.id())).collect();
        let chunks = self.snap.meta_chunks_at(T::KIND, &pairs)?;
        let decode = |(v, want): &(&[u8], Vec<Id>)| codec::decode_meta_times(v, Pick::Ids(want));
        let parts: Vec<Vec<(Id, i64)>> = if chunks.len() >= PAR_THRESHOLD && super::parallel_ok() {
            chunks.par_iter().map(decode).collect::<Result<_>>()?
        } else {
            chunks.iter().map(decode).collect::<Result<_>>()?
        };
        let started: FxHashSet<Id> = parts.into_iter().flatten().filter(|(_, t)| stamp_of(*t) <= at).map(|(id, _)| id).collect();
        let mut last: FxHashMap<Id, Stamp> = FxHashMap::default();
        for &(id, _, expires) in cells {
            let e = last.entry(id).or_insert(expires);
            *e = (*e).max(expires);
        }
        rows.retain(|e| started.contains(&e.id()) && last.get(&e.id()).is_none_or(|l| *l <= at));
        Ok(())
    }

    /// Take the elements out of (element, meta) pairs, noting the meta data.
    fn note_states<T: Stored>(&self, states: Vec<(T, Meta)>) -> Vec<T> {
        let mut metas = self.attic_meta.borrow_mut();
        states
            .into_iter()
            .map(|(e, m)| {
                metas.insert((T::KIND, e.id(), e.expires()), m);
                e
            })
            .collect()
    }

    /// The attic states at the read time of the given ids.
    fn attic_by_ids<T: Stored>(&self, ids: &[Id]) -> Result<Vec<T>> {
        let mut sorted = ids.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        let at = self.time();
        let pairs = self.snap.attic_cells(T::KIND, &sorted)?.into_iter().filter(|e| e.2 > at).map(|e| (e.1, e.0)).collect();
        self.attic_at_pairs::<T>(pairs)
    }

    /// Positions of nodes at the read time: current rows and attic states
    /// without their tags, the attic id index read once.
    fn nodes_untagged_at(&self, sorted: &[Id]) -> Result<Vec<Node>> {
        let chunks = self.snap.chunks_with_ids(Kind::Node, sorted)?;
        let mut out = par_flat_map(&self.limits, &chunks, |(v, want)| codec::decode_nodes(v, Pick::Ids(want), false))?;
        let cells = self.snap.attic_cells(Kind::Node, sorted)?;
        self.keep_current_with(&mut out, &cells)?;
        let at = self.time();
        let pairs = cells.into_iter().filter(|e| e.2 > at).map(|e| (e.1, e.0)).collect();
        let chunks = self.snap.attic_chunks_at(Kind::Node, pairs)?;
        out.extend(par_flat_map(&self.limits, &chunks, |(v, want)| Node::attic_states(v, Pick::Ids(want), at, false))?.into_iter().map(|(n, _)| n));
        out.sort_unstable_by_key(|e| e.id());
        out.dedup_by_key(|e| e.id());
        Ok(out)
    }

    fn attic_at_pairs<T: Stored>(&self, pairs: Vec<(Cell, Id)>) -> Result<Vec<T>> {
        let at = self.time();
        let chunks = self.snap.attic_chunks_at(T::KIND, pairs)?;
        Ok(self.note_states(par_flat_map(&self.limits, &chunks, |(v, want)| T::attic_states(v, Pick::Ids(want), at, true))?))
    }

    /// Elements of a set as a query at the read time sees them, which may
    /// not be the time they were read at (`filter_attic_elements`): gone if
    /// they did not exist then, else with tags and meta data of that time.
    pub fn states_for_set<T: Stored>(&self, mut elems: Vec<T>) -> Result<Vec<T>> {
        if !T::has_history() {
            return Ok(elems);
        }
        let ids: Vec<Id> = elems.iter().map(|e| e.id()).collect();
        let states: FxHashMap<Id, T> = self.by_ids::<T>(&ids)?.into_iter().map(|e| (e.id(), e)).collect();
        let metas = self.metas_of(&states.values().collect::<Vec<_>>())?;
        elems.retain_mut(|e| {
            let Some(s) = states.get(&e.id()) else { return false };
            if s.expires() != NOW {
                e.set_expires(s.expires());
                e.set_tags(s.tags().clone());
                if let Some(m) = metas.get(&s.set_key()) {
                    self.attic_meta.borrow_mut().insert((T::KIND, e.id(), s.expires()), *m);
                }
            }
            true
        });
        Ok(elems)
    }

    /// Elements with the given ids, sorted by id.
    pub fn by_ids<T: Stored>(&self, ids: &[Id]) -> Result<Vec<T>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let chunks = self.snap.chunks_at(T::KIND, self.cells_of(T::KIND, ids)?.into_iter().map(|(id, c)| (c, id)).collect())?;
        let mut out = decode_chunks(&self.limits, &chunks, |(v, _)| *v, |(v, want)| T::decode(v, Pick::Ids(want)))?;
        if self.in_attic::<T>()? {
            self.keep_current_at(&mut out)?;
            out.extend(self.attic_by_ids::<T>(ids)?);
        }
        sort_by_id(&mut out);
        out.dedup_by_key(|e| e.id());
        Ok(out)
    }

    /// `by_ids::<Node>` for ids (sorted, distinct) that are mostly nodes of
    /// `ways` (`whole`: all nodes of the ways are among the ids). A way's
    /// nodes lie in its stored box. Where the boxes put many of the ids into
    /// few node chunks (`dense_work`), those chunks are read by their cells,
    /// without the id index, each searched for the wanted nodes of the ways
    /// around it: the nodes of the ways of a town are spread over all chunks
    /// of its tiles anyway, and the index costs a bucket search per few ids.
    /// The ids not found there are read by the index.
    pub fn nodes_near(&self, ids: &[Id], ways: &[&Way], whole: bool) -> Result<Vec<Node>> {
        if ids.len() < DENSE_MIN || self.in_attic::<Node>()? {
            return self.by_ids::<Node>(ids);
        }
        let (work, lists) = self.dense_work(ids, ways, whole)?;
        let held = self.limits.hold(lists_bytes(&lists));
        if work.is_empty() || held.is_none() {
            return self.by_ids::<Node>(ids);
        }
        // A node is stored once: whatever chunk holds an id holds its node.
        let mut out = decode_chunks(&self.limits, &work, |(v, _)| *v, |(v, l)| <Node as crate::update::Chunked>::decode(v, Pick::Ids(&lists[*l])))?;
        sort_by_id(&mut out);
        let rest = not_found(ids, out.iter().map(|n| n.id));
        if !rest.is_empty() {
            out.extend(self.by_ids::<Node>(&rest)?);
            sort_by_id(&mut out);
        }
        Ok(out)
    }

    /// The node chunks worth reading whole for the wanted nodes `ids`
    /// (sorted, distinct) of `ways` (`nodes_near`), each with the place of
    /// its wanted ids in the lists returned with them.
    ///
    /// The wanted nodes of a way are credited evenly to the level-16 tiles
    /// of its box; ways whose box spans more than DENSE_TILES tiles credit
    /// none (a long road crosses few of the tiles of its box). Runs of tiles
    /// with consecutive codes are read whole when they are credited at
    /// least DENSE_PER_CHUNK wanted nodes per chunk: a chunk read for few
    /// nodes costs more than the index lookups of those nodes, and a chunk
    /// without any (a tile of a box that the way does not cross) is lost.
    /// A chunk is searched for the wanted nodes of the ways whose boxes
    /// meet the runs it meets, a short list of ids near its own (all ids:
    /// 1-3 % more CPU on routes and road networks).
    #[allow(clippy::type_complexity)]
    fn dense_work(&self, ids: &[Id], ways: &[&Way], whole: bool) -> Result<(Vec<(&'s [u8], usize)>, Vec<Vec<Id>>)> {
        // the ways that tell where their nodes lie, with the tiles of their
        // boxes and their wanted nodes (all of them when `whole`)
        let mut boxed: Vec<(&Way, [u32; 4], Vec<Id>)> = Vec::new();
        let mut weight: FxHashMap<u32, f32> = FxHashMap::default();
        for &w in ways {
            let b = w.bbox;
            if b.is_empty() || b.may_cross() {
                continue;
            }
            let t = [b.y0 >> 16, b.x0 >> 16, b.y1 >> 16, b.x1 >> 16];
            let tiles = (t[2] - t[0] + 1) as u64 * (t[3] - t[1] + 1) as u64;
            if tiles > LIST_TILES {
                continue;
            }
            let own: Vec<Id> = if whole { Vec::new() } else { w.nodes.iter().copied().filter(|n| ids.binary_search(n).is_ok()).collect() };
            let n = if whole { w.nodes.len() } else { own.len() };
            if n == 0 {
                continue;
            }
            if tiles <= DENSE_TILES {
                let share = n as f32 / tiles as f32;
                for ty in t[0]..=t[2] {
                    for tx in t[1]..=t[3] {
                        *weight.entry(crate::geo::morton(ty, tx)).or_default() += share;
                    }
                }
            }
            boxed.push((w, t, own));
        }
        if weight.values().sum::<f32>() < DENSE_MIN as f32 {
            return Ok(Default::default());
        }
        let mut tiles: Vec<(u32, f32)> = weight.into_iter().collect();
        tiles.sort_unstable_by_key(|t| t.0);
        let mut runs: Vec<(CodeRange, f32)> = Vec::new();
        let mut run_of: FxHashMap<u32, usize> = FxHashMap::default();
        for (t, w) in tiles {
            match runs.last_mut() {
                Some((r, rw)) if r.hi + 1 == t => {
                    r.hi = t;
                    *rw += w;
                }
                _ => runs.push((CodeRange { level: MAX_LEVEL, lo: t, hi: t }, w)),
            }
            run_of.insert(t, runs.len() - 1);
        }
        // A run credited fewer nodes than one chunk needs is never read
        // whole: dropped before its chunks are looked up (the boundaries
        // of a state cross thousands of tiles with a few nodes each).
        let mut place = vec![usize::MAX; runs.len()];
        let mut kept = Vec::new();
        for (i, r) in runs.into_iter().enumerate() {
            if r.1 >= DENSE_PER_CHUNK {
                place[i] = kept.len();
                kept.push(r);
            }
        }
        let runs = kept;
        if runs.is_empty() {
            return Ok(Default::default());
        }
        run_of.retain(|_, r| {
            *r = place[*r];
            *r != usize::MAX
        });
        let ranges: Vec<CodeRange> = runs.iter().map(|r| r.0).collect();
        let keyed = self.snap.chunks_in_ranges_keyed(Kind::Node, &ranges)?;
        // the chunks of each run taken
        let mut spans: Vec<Option<std::ops::Range<usize>>> = vec![None; runs.len()];
        for (i, (r, w)) in runs.iter().enumerate() {
            let lo = crate::store::chunk_key(Cell::tile(r.lo), 0);
            let hi = crate::store::chunk_key(Cell::tile(r.hi), u64::MAX);
            // the chunk that holds the low key, and those starting up to the high key
            let first = keyed.partition_point(|(k, _)| *k <= lo).saturating_sub(1);
            let end = keyed.partition_point(|(k, _)| *k <= hi);
            if first < end && *w >= DENSE_PER_CHUNK * (end - first) as f32 {
                spans[i] = Some(first..end);
            }
        }
        if spans.iter().all(Option::is_none) {
            return Ok(Default::default());
        }
        // the wanted nodes of the ways of each run, also of the ways too long
        // to credit their tiles: their nodes in the chunks read are to be
        // found there, not read again by the index
        let mut lists: Vec<Vec<Id>> = vec![Vec::new(); runs.len()];
        let mut mine: Vec<usize> = Vec::new();
        for (w, t, wanted) in &boxed {
            mine.clear();
            for ty in t[0]..=t[2] {
                for tx in t[1]..=t[3] {
                    if let Some(&r) = run_of.get(&crate::geo::morton(ty, tx)) {
                        if !mine.contains(&r) {
                            mine.push(r);
                        }
                    }
                }
            }
            let nodes = if whole { &w.nodes } else { wanted };
            for &r in &mine {
                lists[r].extend_from_slice(nodes);
            }
        }
        for l in &mut lists {
            l.sort_unstable();
            l.dedup();
        }
        // Each chunk read is searched for the lists of the runs it meets,
        // from its key up to that of the next chunk (it ends there or
        // before): a chunk across the border of a run holds nodes of the
        // ways of the next one too.
        let mut take = vec![false; keyed.len()];
        for span in spans.into_iter().flatten() {
            take[span].fill(true);
        }
        let bounds: Vec<(crate::store::ChunkKey, crate::store::ChunkKey)> = runs.iter().map(|(r, _)| (crate::store::chunk_key(Cell::tile(r.lo), 0), crate::store::chunk_key(Cell::tile(r.hi), u64::MAX))).collect();
        let mut work: Vec<(&[u8], usize)> = Vec::new();
        let mut first = 0;
        for (j, (k, v)) in keyed.iter().enumerate() {
            if !take[j] {
                continue;
            }
            let end = keyed.get(j + 1).map(|n| n.0);
            // the runs ascend and do not overlap: those that end before this
            // chunk end before the later ones too
            while first < runs.len() && bounds[first].1 < *k {
                first += 1;
            }
            let met = runs.len().min(first + bounds[first..].partition_point(|b| end.is_none_or(|e| b.0 < e)));
            let l = match met - first {
                0 => continue,
                1 => first,
                _ => {
                    let mut all: Vec<Id> = lists[first..met].concat();
                    all.sort_unstable();
                    all.dedup();
                    lists.push(all);
                    lists.len() - 1
                }
            };
            work.push((*v, l));
        }
        #[cfg(test)]
        DENSE_READS.set(DENSE_READS.get() + !work.is_empty() as usize);
        Ok((work, lists))
    }

    /// Ways with the given ids, without their tags (for geometry), sorted by id.
    pub fn ways_untagged(&self, ids: &[Id]) -> Result<Vec<Way>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let chunks = self.snap.chunks_at(Kind::Way, self.cells_of(Kind::Way, ids)?.into_iter().map(|(id, c)| (c, id)).collect())?;
        let mut out = decode_chunks(&self.limits, &chunks, |(v, _)| *v, |(v, want)| codec::decode_ways(v, Pick::Ids(want), false))?;
        if self.in_attic::<Way>()? {
            let mut sorted = ids.to_vec();
            sorted.sort_unstable();
            sorted.dedup();
            let cells = self.snap.attic_cells(Kind::Way, &sorted)?;
            self.keep_current_with(&mut out, &cells)?;
            let at = self.time();
            let pairs = cells.into_iter().filter(|e| e.2 > at).map(|e| (e.1, e.0)).collect();
            let chunks = self.snap.attic_chunks_at(Kind::Way, pairs)?;
            out.extend(par_flat_map(&self.limits, &chunks, |(v, want)| Way::attic_states(v, Pick::Ids(want), at, false))?.into_iter().map(|(w, _)| w));
        }
        sort_by_id(&mut out);
        out.dedup_by_key(|w| w.id);
        Ok(out)
    }

    /// All elements stored in the given cell ranges that pass `keep`.
    pub fn in_ranges<T: Stored>(&self, ranges: &[CodeRange], keep: impl Fn(&T) -> bool + Sync + Send) -> Result<Vec<T>> {
        self.in_ranges_by(ranges, T::decode, keep)
    }

    /// `in_ranges` with a decoder of its own (e.g. without tags).
    pub fn in_ranges_by<T: Stored>(&self, ranges: &[CodeRange], decode: impl Fn(&[u8], Pick) -> Result<Vec<T>> + Sync + Send, keep: impl Fn(&T) -> bool + Sync + Send) -> Result<Vec<T>> {
        self.in_ranges_order(ranges, decode, keep, true)
    }

    /// `in_ranges` in the order of the chunks where no attic data is read
    /// (sorted by cell and id, not by id), for a caller that sorts what it
    /// keeps of them: `node(newer:..)(bbox)` sorted the 1.5 M nodes of its
    /// box for the few it returns.
    pub fn in_ranges_unsorted<T: Stored>(&self, ranges: &[CodeRange], keep: impl Fn(&T) -> bool + Sync + Send) -> Result<Vec<T>> {
        self.in_ranges_order(ranges, T::decode, keep, false)
    }

    fn in_ranges_order<T: Stored>(&self, ranges: &[CodeRange], decode: impl Fn(&[u8], Pick) -> Result<Vec<T>> + Sync + Send, keep: impl Fn(&T) -> bool + Sync + Send, sorted: bool) -> Result<Vec<T>> {
        let chunks = self.snap.chunks_in_ranges(T::KIND, ranges)?;
        let mut out = decode_chunks(&self.limits, &chunks, |v| *v, |v| {
            let mut es = decode(v, Pick::Cells(ranges))?;
            es.retain(|e| keep(e));
            // retain keeps the capacity of the whole chunk; without this a
            // scan of many chunks holds memory for every element it decoded
            es.shrink_to_fit();
            Ok(es)
        })?;
        if self.in_attic::<T>()? {
            self.keep_current_at(&mut out)?;
            let at = self.time();
            let chunks = self.snap.attic_chunks_in_ranges(T::KIND, ranges)?;
            let states = par_flat_map(&self.limits, &chunks, |v| {
                let mut es = T::attic_states(v, Pick::Cells(ranges), at, true)?;
                es.retain(|e| keep(&e.0));
                Ok(es)
            })?;
            out.extend(self.note_states(states));
        } else if !sorted {
            return Ok(out);
        }
        sort_by_id(&mut out);
        out.dedup_by_key(|e| e.id());
        Ok(out)
    }

    /// Current cells of the ids found in the id index, sorted by id (ids
    /// need not be sorted), as `Snapshot::cells_of`. Those of ways and
    /// relations are kept for the query: a relation query looks up the
    /// cells of the member ways to test them (`rel_geoms_for_bbox`), and a
    /// recursion after it reads the same ways. Node ids are too many to
    /// keep, and are seldom looked up twice.
    pub fn cells_of(&self, kind: Kind, ids: &[Id]) -> Result<Vec<(Id, Cell)>> {
        if !matches!(kind, Kind::Way | Kind::Relation) {
            return self.snap.cells_of(kind, ids);
        }
        let mut out = Vec::new();
        let mut rest = Vec::new();
        {
            let cache = self.cells.borrow();
            if cache.is_empty() {
                rest.extend_from_slice(ids);
            } else {
                for &id in ids {
                    match cache.get(&(kind, id)) {
                        Some(c) => out.push((id, *c)),
                        None => rest.push(id),
                    }
                }
            }
        }
        let hits = !out.is_empty();
        if !rest.is_empty() {
            let found = self.snap.cells_of(kind, &rest)?;
            if found.len() <= CELL_CACHE_LIMIT {
                self.cache_cells(kind, &found);
            }
            if !hits {
                return Ok(found);
            }
            out.extend(found);
        }
        out.sort_unstable();
        out.dedup();
        Ok(out)
    }

    /// Adds cells to the cache (`cells_of`), within CELL_CACHE_LIMIT
    /// entries and within the memory estimate, which counts the table of
    /// the cache (`MemBudget::kept`): when the table would have to grow
    /// beyond the room left, the cache stays as it is.
    fn cache_cells(&self, kind: Kind, found: &[(Id, Cell)]) {
        let mut cache = self.cells.borrow_mut();
        if cache.len() + found.len() > CELL_CACHE_LIMIT {
            *cache = FxHashMap::default();
        }
        let need = cache.len() + found.len();
        let grow = need > cache.capacity();
        if grow && self.limits.mem.as_ref().is_some_and(|m| !m.has_room(cell_table_bytes(need).saturating_sub(self.cells_bytes.get()))) {
            self.count_cells(cell_table_bytes(cache.capacity()));
            return;
        }
        cache.extend(found.iter().map(|&(id, c)| ((kind, id), c)));
        self.count_cells(cell_table_bytes(cache.capacity()));
    }

    /// The memory estimate holds `bytes` for the cell cache from now on.
    fn count_cells(&self, bytes: u64) {
        let was = self.cells_bytes.replace(bytes);
        if let Some(m) = &self.limits.mem {
            m.rekeep(was, bytes);
        }
    }

    /// The (cell, id) of those of `ids` whose current cell has a loose
    /// rectangle (`Cell::loose_rect`) that `near` accepts; `near` accepts
    /// only rectangles that meet `rects` or cross the antimeridian. Such
    /// cells lie in the ranges of `rects`, or at levels 0 to 2, whose loose
    /// rectangles all cross it. The members of a few large relations near
    /// a small box (a map call over a boundary or a route) are 10^5 ways
    /// in 5 x 10^4 id index buckets, and the way chunks of the box a few
    /// hundred: then their heads are read, each searched for the ids,
    /// instead of the index.
    pub fn cells_near(&self, kind: Kind, ids: &[Id], rects: &[Rect], near: impl Fn(&Rect) -> bool) -> Result<Vec<(Cell, Id)>> {
        let mut sorted = ids.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        let mut buckets = sorted.iter().map(|id| id >> codec::ID_BUCKET_BITS).collect::<Vec<_>>();
        buckets.dedup();
        let near_pairs = |pairs: Vec<(Cell, Id)>| pairs.into_iter().filter(|(c, _)| near(&c.loose_rect())).collect();
        #[cfg(not(test))]
        let always = false;
        #[cfg(test)]
        let always = REGION_ALWAYS.get();
        if buckets.len() >= REGION_BUCKETS_PER_CHUNK || always {
            let mut ranges = ranges_for(kind, rects);
            ranges.extend((0..=2).map(|level| CodeRange { level, lo: 0, hi: u32::MAX }));
            let ranges = merge_ranges(ranges);
            // The walk stops past the chunks the buckets pay for: a large box
            // has 10^5 of them, and stepping over them cost more than the
            // index lookups.
            let max = if always { usize::MAX } else { buckets.len() / REGION_BUCKETS_PER_CHUNK };
            if let Some(chunks) = self.snap.chunks_in_ranges_upto(kind, &ranges, max)? {
                // An element is stored once: whatever chunk holds an id holds its place.
                let keys = decode_chunks(&self.limits, &chunks, |v| *v, |v| Ok(codec::decode_keys(v, Pick::Ids(&sorted))?.into_iter().map(|(c, id)| CellKey(c, id)).collect()))?;
                return Ok(near_pairs(keys.into_iter().map(|k| (k.0, k.1)).collect()));
            }
        }
        Ok(near_pairs(self.cells_of(kind, &sorted)?.into_iter().map(|(id, c)| (c, id)).collect()))
    }

    /// Current cells and any historical cells that could hold these ids at the read time.
    pub fn candidate_cells(&self, kind: Kind, sorted: &[Id]) -> Result<Vec<(Id, Cell)>> {
        let mut cells = self.cells_of(kind, sorted)?;
        let at = self.time();
        if at != NOW && kind != Kind::Area {
            if !self.snap.has_attic()? {
                return Err(super::Abort(NO_ATTIC.to_string()).into());
            }
            cells.extend(self.snap.attic_cells(kind, sorted)?.into_iter()
                .filter(|&(_, _, expires)| expires > at)
                .map(|(id, cell, _)| (id, cell)));
        }
        Ok(cells)
    }

    /// Ways without tags at known (cell, id) positions.
    pub fn ways_untagged_at(&self, pairs: Vec<(Cell, Id)>) -> Result<Vec<Way>> {
        if self.in_attic::<Way>()? {
            return self.ways_untagged(&pairs.iter().map(|(_, id)| *id).collect::<Vec<_>>());
        }
        let chunks = self.snap.chunks_at(Kind::Way, pairs)?;
        let mut out = decode_chunks(&self.limits, &chunks, |(v, _)| *v, |(v, want)| codec::decode_ways(v, Pick::Ids(want), false))?;
        sort_by_id(&mut out);
        Ok(out)
    }

    /// The elements in the ranges whose tags pass `keep`, which must be
    /// all of `filters` (they are tested on the tag references,
    /// `TagFilter::ref_test`); without `sorted` in the order of the chunks,
    /// as `in_ranges_unsorted`.
    pub fn in_ranges_tagged<T: Stored>(&self, ranges: &[CodeRange], filters: &[TagFilter], chunk: &(dyn Fn(&[u8]) -> bool + Sync), keep: &(dyn Fn(&Tags) -> bool + Sync), sorted: bool) -> Result<Vec<T>> {
        if self.in_attic::<T>()? {
            return self.in_ranges(ranges, |e: &T| keep(e.tags()));
        }
        let chunks = self.snap.chunks_in_ranges(T::KIND, ranges)?;
        let keys = required_keys(filters);
        // the key regex of a `[~"k"~"v"]` filter, asked once per key of a chunk
        let key_res: Vec<&crate::exec::filter::Ere> = filters.iter().filter_map(|f| match f { TagFilter::KeyRegex { key, .. } => Some(key), _ => None }).collect();
        let key_fns: Vec<Box<dyn Fn(&str) -> bool + Sync + '_>> = key_res.iter().map(|re| Box::new(move |k: &str| re.is_match(k)) as Box<dyn Fn(&str) -> bool + Sync + '_>).collect();
        let key_tests: Vec<&(dyn Fn(&str) -> bool + Sync)> = key_fns.iter().map(|b| &**b).collect();
        // A required key lies in the key table of a chunk as its bytes: where
        // they do not occur in the payload at all, no element has the key, and
        // the chunk is dropped before anything of it is read (to reach the key
        // table of a way chunk every way has to be stepped over).
        let key_bytes = keys.iter().filter(|k| k.len() >= 3 && k.is_ascii()).map(|k| regex::bytes::Regex::new(&regex::escape(k))).collect::<std::result::Result<Vec<_>, _>>()?;
        let chunk = &|data: &[u8]| key_bytes.iter().all(|re| re.is_match(data)) && chunk(data);
        let refs: Vec<codec::RefTest> = filters.iter().map(TagFilter::ref_test).collect();
        let test = codec::TagTest { chunk, keep, keys: &keys, key_tests: &key_tests, refs: Some(&refs) };
        let mut out = decode_chunks(&self.limits, &chunks, |v| *v, |v| T::decode_where(v, Pick::Cells(ranges), test))?;
        if !sorted {
            return Ok(out);
        }
        sort_by_id(&mut out);
        out.dedup_by_key(|e| e.id());
        Ok(out)
    }

    /// Every element of a kind (used only for queries without any index).
    pub fn all<T: Stored>(&self, keep: impl Fn(&T) -> bool + Sync + Send) -> Result<Vec<T>> {
        let chunks = self.snap.all_chunks(T::KIND)?;
        let mut out = par_flat_map(&self.limits, &chunks, |v| {
            let mut es = T::decode(v, Pick::All)?;
            es.retain(|e| keep(e));
            // retain keeps the capacity of the whole chunk; without this a
            // scan of many chunks holds memory for every element it decoded
            es.shrink_to_fit();
            Ok(es)
        })?;
        if self.in_attic::<T>()? {
            self.keep_current_at(&mut out)?;
            let at = self.time();
            let chunks = self.snap.attic_all_chunks(T::KIND)?;
            let states = par_flat_map(&self.limits, &chunks, |v| {
                let mut es = T::attic_states(v, Pick::All, at, true)?;
                es.retain(|e| keep(&e.0));
                Ok(es)
            })?;
            out.extend(self.note_states(states));
        }
        sort_by_id(&mut out);
        Ok(out)
    }

    /// Elements at known (cell, id) positions.
    pub fn at<T: Stored>(&self, pairs: Vec<(Cell, Id)>) -> Result<Vec<T>> {
        self.at_where(pairs, None)
    }

    /// `at` without the elements that fail `test`, which are not decoded
    /// whole (`Stored::decode_where`).
    pub fn at_where<T: Stored>(&self, pairs: Vec<(Cell, Id)>, test: Option<codec::TagTest>) -> Result<Vec<T>> {
        // In batches, so that a query with millions of candidates (a common
        // key over a country) sees its deadline while they are grouped by
        // chunk; a chunk on a batch border is read twice for disjoint ids.
        const BATCH: usize = 1 << 20;
        let historical = self.in_attic::<T>()?;
        let mut out = Vec::new();
        for part in pairs.chunks(BATCH) {
            self.limits.check()?;
            let work = self.snap.chunks_at(T::KIND, part.to_vec())?;
            out.extend(decode_chunks(&self.limits, &work, |(v, _)| *v, |(v, want)| match test {
                Some(t) => T::decode_where(v, Pick::Ids(want), t),
                None => T::decode(v, Pick::Ids(want)),
            })?);
        }
        if historical {
            self.keep_current_at(&mut out)?;
            let mut archived = self.attic_at_pairs::<T>(pairs)?;
            if let Some(test) = test {
                archived.retain(|e| (test.keep)(e.tags()));
            }
            out.extend(archived);
        }
        sort_by_id(&mut out);
        out.dedup_by_key(|e| e.id());
        Ok(out)
    }

    /// The elements of `src` that pass `keep` (as `in_ranges` and `at`), or
    /// None as soon as those read so far are too many: after each chunk
    /// `over` gets their number and the sum of their `weight`, and once it
    /// holds no further chunk is decoded. `over` must not turn false again
    /// as both grow. Lets a caller try a source whose cost only shows while
    /// it is read (relations with their members), and lose about what it
    /// allows. The pairs of `At` are read in one batch (see `at`).
    pub fn bounded<T: Stored>(&self, src: Source<'_>, keep: impl Fn(&T) -> bool + Sync + Send, weight: impl Fn(&T) -> usize + Sync + Send, over: impl Fn(usize, usize) -> bool + Sync + Send) -> Result<Option<Vec<T>>> {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
        let (count, sum, stop) = (AtomicUsize::new(0), AtomicUsize::new(0), AtomicBool::new(false));
        let take = |mut es: Vec<T>| {
            es.retain(|e| keep(e));
            es.shrink_to_fit();
            let w: usize = es.iter().map(&weight).sum();
            let n = count.fetch_add(es.len(), Relaxed) + es.len();
            let s = sum.fetch_add(w, Relaxed) + w;
            if over(n, s) {
                stop.store(true, Relaxed);
            }
            es
        };
        if self.in_attic::<T>()? {
            let items = match src {
                Source::Ranges(ranges) => self.in_ranges::<T>(ranges, &keep)?,
                Source::At(pairs) => self.at::<T>(pairs)?,
            };
            let out = take(items);
            return Ok((!stop.load(Relaxed)).then_some(out));
        }
        let mut out = match src {
            Source::Ranges(ranges) => {
                let chunks = self.snap.chunks_in_ranges(T::KIND, ranges)?;
                decode_chunks(&self.limits, &chunks, |v| *v, |v| if stop.load(Relaxed) { Ok(Vec::new()) } else { Ok(take(T::decode(v, Pick::Cells(ranges))?)) })?
            }
            Source::At(pairs) => {
                let work = self.snap.chunks_at(T::KIND, pairs)?;
                decode_chunks(&self.limits, &work, |(v, _)| *v, |(v, want)| if stop.load(Relaxed) { Ok(Vec::new()) } else { Ok(take(T::decode(v, Pick::Ids(want))?)) })?
            }
        };
        if stop.load(Relaxed) {
            return Ok(None);
        }
        sort_by_id(&mut out);
        out.dedup_by_key(|e| e.id());
        Ok(Some(out))
    }

    /// Candidate (cell, id) pairs from the tag index. `ranges` optionally
    /// restricts the cells. Entries with truncated keys or values are always
    /// included; callers verify candidates against the element.
    pub fn tag_candidates(&self, kind: Kind, f: &TagFilter, ranges: Option<&[CodeRange]>) -> Result<Vec<(Cell, Id)>> {
        if let Some(mut out) = self.tag_candidates_par(kind, f, ranges, |_| true, usize::MAX)? {
            self.limits.check()?;
            out.sort_unstable();
            out.dedup();
            return Ok(out);
        }
        let mut out = Vec::new();
        let mut n = 0u32;
        self.scan_candidates(kind, f, ranges, || true, |cell, ids| {
            n = n.wrapping_add(1);
            if n % 4096 == 0 {
                self.limits.check()?;
            }
            self.limits.account_pairs(ids.len())?;
            out.extend(ids.iter().map(|id| (cell, *id)));
            Ok(Scan::Next)
        })?;
        // sorting millions of candidates takes a second or more
        self.limits.check()?;
        out.sort_unstable();
        out.dedup();
        Ok(out)
    }

    /// `tag_candidates` that gives up: None once the scan has visited more
    /// than `max_steps` values and cell groups of the index (a regex prefix
    /// shared by many values, a common value). Lets a caller try the index
    /// where another source may cost less, and lose at most `max_steps`
    /// index steps.
    pub fn tag_candidates_bounded(&self, kind: Kind, f: &TagFilter, ranges: Option<&[CodeRange]>, max_steps: usize) -> Result<Option<Vec<(Cell, Id)>>> {
        let mut out = Vec::new();
        let steps = std::cell::Cell::new(0usize);
        let step = || {
            steps.set(steps.get() + 1);
            steps.get() <= max_steps
        };
        let mut over = false;
        self.scan_candidates(kind, f, ranges, step, |cell, ids| {
            if !step() {
                over = true;
                return Ok(Scan::Stop);
            }
            if steps.get() % 4096 == 0 {
                self.limits.check()?;
            }
            out.extend(ids.iter().map(|id| (cell, *id)));
            Ok(Scan::Next)
        })?;
        if over || steps.get() > max_steps {
            return Ok(None);
        }
        self.limits.check()?;
        out.sort_unstable();
        out.dedup();
        Ok(Some(out))
    }

    /// The pairs (sorted) that the tag index also lists for `f`, or None
    /// once the scan has taken more than `max_steps` steps (as
    /// `tag_candidates_bounded`). An element has its tag index entries in
    /// its own cell, so a pair that one filter lists and another does not
    /// is an element without one of the tags.
    pub fn tag_intersect(&self, kind: Kind, f: &TagFilter, ranges: Option<&[CodeRange]>, pairs: &[(Cell, Id)], max_steps: usize) -> Result<Option<Vec<(Cell, Id)>>> {
        let mut hit = vec![false; pairs.len()];
        let steps = std::cell::Cell::new(0usize);
        let step = || {
            steps.set(steps.get() + 1);
            steps.get() <= max_steps
        };
        let mut over = false;
        self.scan_candidates(kind, f, ranges, step, |cell, ids| {
            if !step() {
                over = true;
                return Ok(Scan::Stop);
            }
            if steps.get() % 4096 == 0 {
                self.limits.check()?;
            }
            let lo = pairs.partition_point(|p| p.0 < cell);
            let run = &pairs[lo..lo + pairs[lo..].partition_point(|p| p.0 == cell)];
            if !run.is_empty() {
                for id in ids {
                    if let Ok(i) = run.binary_search_by_key(id, |p| p.1) {
                        hit[lo + i] = true;
                    }
                }
            }
            Ok(Scan::Next)
        })?;
        if over || steps.get() > max_steps {
            return Ok(None);
        }
        Ok(Some(pairs.iter().zip(hit).filter(|(_, h)| *h).map(|(p, _)| *p).collect()))
    }

    /// Chunks of a kind in the cell ranges, and in all.
    pub fn chunk_share(&self, kind: Kind, ranges: &[CodeRange]) -> Result<(usize, u64)> {
        let total = self.snap.chunk_count(kind)?;
        if total == 0 {
            return Ok((0, 0));
        }
        Ok((self.snap.chunks_in_ranges(kind, ranges)?.len(), total))
    }

    /// Candidates from the tag index without ranges, kept when their cell
    /// lies in `within` (a filter, not a seek per range and value), or None
    /// once more than `max` are kept. On several threads where the key has
    /// many values (`tag_candidates_par`).
    pub fn tag_candidates_in(&self, kind: Kind, f: &TagFilter, within: Option<&[CodeRange]>, max: usize) -> Result<Option<Vec<(Cell, Id)>>> {
        if let Some(mut out) = self.tag_candidates_par(kind, f, None, |cell| within.is_none_or(|r| cell_in_ranges(cell, r)), max)? {
            if out.len() > max {
                return Ok(None);
            }
            self.limits.check()?;
            out.sort_unstable();
            out.dedup();
            return Ok(Some(out));
        }
        let mut out = Vec::new();
        let mut n = 0u32;
        let mut over = false;
        self.scan_candidates(kind, f, None, || true, |cell, ids| {
            n = n.wrapping_add(1);
            if n % 4096 == 0 {
                self.limits.check()?;
            }
            if within.is_none_or(|r| cell_in_ranges(cell, r)) {
                self.limits.account_pairs(ids.len())?;
                out.extend(ids.iter().map(|id| (cell, *id)));
                if out.len() > max {
                    over = true;
                    return Ok(Scan::Stop);
                }
            }
            Ok(Scan::Next)
        })?;
        if over {
            return Ok(None);
        }
        self.limits.check()?;
        out.sort_unstable();
        out.dedup();
        Ok(Some(out))
    }

    /// `tag_candidates` on several threads (`Snapshot::scan_tags_par`) for
    /// a regex or `[key]` filter on a key with more than `par_scan_values()`
    /// values: such a scan reads many index pages, mostly from disk, and a
    /// thread waits for each read (`nwr["website"~"example",i]` reads
    /// 10^5 pages). Counting the values first reads the start of the scan,
    /// which the threads then find in memory. None: the filter is of
    /// another kind, the key has fewer values, or the threads cannot read
    /// the same snapshot; the caller scans on its own thread.
    /// The threads stop once more than `max` pairs are kept, and then
    /// return more than `max`.
    fn tag_candidates_par(&self, kind: Kind, f: &TagFilter, ranges: Option<&[CodeRange]>, keep: impl Fn(Cell) -> bool + Sync, max: usize) -> Result<Option<Vec<(Cell, Id)>>> {
        if self.time() != NOW {
            return Ok(None);
        }
        let (key, re, prefixes) = match f {
            TagFilter::HasKey(key) => (key, None, None),
            TagFilter::Regex { key, re, neg: false, prefixes, .. } => (key, Some(re), prefixes.as_deref()),
            _ => return Ok(None),
        };
        let mut k = Vec::new();
        crate::store::index_part(key, &mut k);
        let limit = par_scan_values();
        let mut n = 0usize;
        let r = self.snap.scan_tags_matching(kind, Index::Current, &k, prefixes, ranges, |_| {
            n += 1;
            if n > limit { Scan::Stop } else { Scan::SkipValue }
        }, |_, _, _| Ok(Scan::Next))?;
        if r != Scan::Stop {
            return Ok(None);
        }
        self.limits.check()?;
        let limits = &self.limits;
        // Values failing the regex are skipped as a whole (`scan_candidates`).
        let pairs = re.and_then(FirstPairs::of);
        let accept = |val: &[u8]| re.is_none_or(|re| value_passes(re, pairs.as_ref(), val));
        // The threads stop past the pairs the memory budget has room for;
        // more than that is then an error.
        let out = self.snap.scan_tags_par(kind, &k, prefixes, ranges, SCAN_THREADS, max.min(limits.pairs_room()), || limits.expired(), accept, keep)?;
        if let Some(out) = &out {
            limits.account_pairs(out.len())?;
        }
        #[cfg(test)]
        PAR_SCANS.set(PAR_SCANS.get() + out.is_some() as usize);
        Ok(out)
    }

    /// Number of tag index candidates for the filter, counting stops past
    /// `cap` (to compare the selectivity of filters cheaply). A scan that
    /// takes more than `cap` steps (values of the key and cell groups, as
    /// `tag_candidates_bounded`) counts as `cap + 1`: a regex prefix shared
    /// by many values that fail the regex would otherwise walk them all.
    pub fn tag_count_capped(&self, kind: Kind, f: &TagFilter, ranges: Option<&[CodeRange]>, cap: usize) -> Result<usize> {
        let mut n = 0usize;
        let steps = std::cell::Cell::new(0usize);
        let step = || {
            steps.set(steps.get() + 1);
            steps.get() <= cap
        };
        self.scan_candidates(kind, f, ranges, step, |_, ids| {
            n += ids.len();
            Ok(if n > cap || !step() { Scan::Stop } else { Scan::Next })
        })?;
        Ok(if steps.get() > cap { n.max(cap + 1) } else { n })
    }

    /// Whether the tag index has any candidate for the filter.
    pub fn tag_exists(&self, kind: Kind, f: &TagFilter) -> Result<bool> {
        let mut found = false;
        self.scan_candidates(kind, f, None, || true, |_, _| {
            found = true;
            Ok(Scan::Stop)
        })?;
        Ok(found)
    }

    /// Index entries (cell, encoded ids) that may match a positive filter.
    /// `visit` is called for every value of the key the scan comes to
    /// (not for `key=value`); false ends the scan.
    fn scan_candidates(&self, kind: Kind, f: &TagFilter, ranges: Option<&[CodeRange]>, mut visit: impl FnMut() -> bool, mut push: impl FnMut(Cell, &[Id]) -> Result<Scan>) -> Result<()> {
        if self.time() == NOW || kind == Kind::Area {
            return self.scan_index(kind, Index::Current, f, ranges, &mut visit, &mut push);
        }
        if !self.snap.has_attic()? {
            return Err(super::Abort(NO_ATTIC.to_string()).into());
        }
        let stopped = std::cell::Cell::new(false);
        let mut push = |cell, ids: &[Id]| {
            let r = push(cell, ids)?;
            stopped.set(r == Scan::Stop);
            Ok(r)
        };
        self.scan_index(kind, Index::Current, f, ranges, &mut visit, &mut push)?;
        if !stopped.get() {
            self.scan_index(kind, Index::Attic, f, ranges, &mut visit, &mut push)?;
        }
        Ok(())
    }

    fn scan_index(&self, kind: Kind, index: Index, f: &TagFilter, ranges: Option<&[CodeRange]>, visit: &mut impl FnMut() -> bool, push: &mut impl FnMut(Cell, &[Id]) -> Result<Scan>) -> Result<()> {
        // Value test for regexes: values failing it are skipped as a whole.
        let pairs = match f {
            TagFilter::Regex { re, neg: false, .. } => FirstPairs::of(re),
            TagFilter::KeyRegex { value, .. } => FirstPairs::of(value),
            _ => None,
        };
        let value_test = |re: &super::filter::Ere, val: &[u8]| value_passes(re, pairs.as_ref(), val);
        let mut accept = |ok: bool| match (visit(), ok) {
            (false, _) => Scan::Stop,
            (true, true) => Scan::Next,
            (true, false) => Scan::SkipValue,
        };
        match f {
            TagFilter::Eq(k, v) => self.snap.scan_tags(kind, index, k, Some(v), ranges, |_, cell, ids| push(cell, ids)),
            TagFilter::HasKey(key) => {
                let mut k = Vec::new();
                crate::store::index_part(key, &mut k);
                self.snap.scan_tags_matching(kind, index, &k, None, ranges, |_| accept(true), |_, cell, ids| push(cell, ids))?;
                Ok(())
            }
            TagFilter::Regex { key, re, neg: false, prefixes, .. } => {
                let mut k = Vec::new();
                crate::store::index_part(key, &mut k);
                self.snap.scan_tags_matching(kind, index, &k, prefixes.as_deref(), ranges, |val| accept(value_test(re, val)), |_, cell, ids| push(cell, ids))?;
                Ok(())
            }
            TagFilter::KeyRegex { key, value, value_prefixes } => {
                for k in self.snap.tag_keys(kind, index)? {
                    // Truncated or hashed keys cannot be tested here: take all
                    // their entries and verify on the elements.
                    let truncated = k.contains(&1);
                    if !truncated && !std::str::from_utf8(&k).is_ok_and(|ks| key.is_match(ks)) {
                        continue;
                    }
                    let prefixes = if truncated { None } else { value_prefixes.as_deref() };
                    let r = self.snap.scan_tags_matching(kind, index, &k, prefixes, ranges, |val| accept(truncated || value_test(value, val)), |_, cell, ids| push(cell, ids))?;
                    if r == Scan::Stop {
                        break;
                    }
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }


    /// Positions of nodes (missing nodes are absent from the map).
    pub fn node_positions(&self, ids: &[Id]) -> Result<FxHashMap<Id, Pt>> {
        let mut out = FxHashMap::with_capacity_and_hasher(ids.len(), Default::default());
        let mut missing = Vec::new();
        {
            let cache = self.pos_cache.borrow();
            for id in ids {
                match cache.get(id) {
                    Some(Some(p)) => {
                        out.insert(*id, *p);
                    }
                    Some(None) => {}
                    None => missing.push(*id),
                }
            }
        }
        if missing.is_empty() {
            return Ok(out);
        }
        missing.sort_unstable();
        missing.dedup();
        let found = if self.in_attic::<Node>()? {
            self.nodes_untagged_at(&missing)?.into_iter().map(|n| NodePos { id: n.id, pos: n.pos }).collect()
        } else {
            let chunks = self.snap.chunks_with_ids(Kind::Node, &missing)?;
            decode_chunks(&self.limits, &chunks, |(v, _)| *v, |(v, want)| Ok(codec::decode_node_positions(v, want)?.into_iter().map(|(id, pos)| NodePos { id, pos }).collect()))?
        };
        let mut cache = self.pos_cache.borrow_mut();
        if cache.len() > POS_CACHE_LIMIT {
            cache.clear();
        }
        cache.reserve(missing.len());
        for n in &found {
            cache.insert(n.id, Some(n.pos));
            out.insert(n.id, n.pos);
        }
        for id in missing {
            cache.entry(id).or_insert(None);
        }
        Ok(out)
    }

    pub fn note_positions(&self, nodes: &[Node]) {
        let mut cache = self.pos_cache.borrow_mut();
        for n in nodes {
            cache.insert(n.id, Some(n.pos));
        }
    }

    /// Ways that reference any of the given nodes.
    pub fn ways_with_nodes(&self, nodes: &[(Id, Pt)]) -> Result<Vec<Way>> {
        if nodes.is_empty() {
            return Ok(Vec::new());
        }
        let ids: FxHashSet<Id> = nodes.iter().map(|(id, _)| *id).collect();
        let mut ranges = Vec::new();
        // Group nodes by tile to keep the range list small.
        let tiles: FxHashSet<u32> = nodes.iter().map(|(_, p)| crate::geo::tile_of(*p)).collect();
        for t in tiles {
            let (ty, tx) = crate::geo::unmorton(t);
            let r = Rect { y0: ty << 16, x0: tx << 16, y1: (ty << 16) | 0xffff, x1: (tx << 16) | 0xffff };
            for level in 0..=MAX_LEVEL {
                ranges.extend(level_ranges(level, &r, true));
            }
        }
        let ranges = merge_ranges(ranges);
        if self.in_attic::<Way>()? {
            return self.in_ranges::<Way>(&ranges, |w| w.nodes.iter().any(|n| ids.contains(n)));
        }
        // A way holds the positions of its nodes in its box (the ranges
        // above rest on that too): one whose box lies apart from the box
        // of the nodes uses none of them.
        let mut span = Rect::EMPTY;
        for (_, p) in nodes {
            span.extend(*p);
        }
        let boxed = |b: &Rect| b.y0 <= span.y1 && span.y0 <= b.y1 && b.x0 <= span.x1 && span.x0 <= b.x1;
        let chunks = self.snap.chunks_in_ranges(Kind::Way, &ranges)?;
        let mut out = decode_chunks(&self.limits, &chunks, |v| *v, |v| codec::decode_ways_using(v, Pick::Cells(&ranges), &boxed, |nds| nds.iter().any(|n| ids.contains(n))))?;
        sort_by_id(&mut out);
        out.dedup_by_key(|w| w.id);
        Ok(out)
    }

    /// Relations having any of the given elements as members.
    pub fn rels_with_members(&self, mtype: ElemType, ids: &[Id]) -> Result<Vec<Relation>> {
        let mut rel_ids = self.snap.relations_with_members(Index::Current, mtype, ids)?;
        if !self.in_attic::<Relation>()? {
            return self.by_ids::<Relation>(&rel_ids);
        }
        // The indexes hold every relation that ever had such a member.
        rel_ids.extend(self.snap.relations_with_members(Index::Attic, mtype, ids)?);
        rel_ids.sort_unstable();
        rel_ids.dedup();
        let wanted: FxHashSet<Id> = ids.iter().copied().collect();
        let mut rels = self.by_ids::<Relation>(&rel_ids)?;
        rels.retain(|r| r.members.iter().any(|m| m.mtype == mtype && wanted.contains(&m.id)));
        Ok(rels)
    }

    /// Meta data of elements of a set, by id and `expires`. Attic states
    /// bring their own; current rows have theirs in the meta table.
    pub fn metas_of<T: Stored>(&self, elems: &[&T]) -> Result<FxHashMap<(Id, Stamp), Meta>> {
        let ids: Vec<Id> = elems.iter().filter(|e| e.expires() == NOW).map(|e| e.id()).collect();
        let mut out: FxHashMap<(Id, Stamp), Meta> = self.meta(T::KIND, &ids)?.into_iter().map(|(id, m)| ((id, NOW), m)).collect();
        let attic = self.attic_meta.borrow();
        for e in elems.iter().filter(|e| e.expires() != NOW) {
            if let Some(m) = attic.get(&(T::KIND, e.id(), e.expires())) {
                out.insert(e.set_key(), *m);
            }
        }
        Ok(out)
    }

    /// `metas_of` in the order of `elems` (None: no meta data). Current
    /// rows go through `meta_in_order`, without the id index and the map.
    pub fn metas_in_order<T: Stored>(&self, elems: &[&T]) -> Result<Vec<Option<Meta>>> {
        if !self.has_read_history() || elems.iter().all(|e| e.expires() == NOW) {
            return self.meta_in_order(T::KIND, &elems.iter().map(|e| (e.cell(), e.id())).collect::<Vec<_>>());
        }
        let metas = self.metas_of(elems)?;
        Ok(elems.iter().map(|e| metas.get(&e.set_key()).copied()).collect())
    }

    /// All versions of elements, deletions included, by time.
    pub fn versions<T: Stored>(&self, ids: &[Id]) -> Result<FxHashMap<Id, Vec<Meta>>> {
        if !self.snap.has_attic()? {
            return Err(super::Abort(NO_ATTIC.to_string()).into());
        }
        let mut sorted = ids.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        let mut out: FxHashMap<Id, Vec<Meta>> = FxHashMap::default();
        for (id, m) in self.meta(T::KIND, &sorted)? {
            out.entry(id).or_default().push(m);
        }
        let pairs: Vec<(Cell, Id)> = self.snap.attic_cells(T::KIND, &sorted)?.into_iter().map(|e| (e.1, e.0)).collect();
        for (v, want) in self.snap.attic_chunks_at(T::KIND, pairs)? {
            for (id, m) in T::attic_metas(v, Pick::Ids(&want))? {
                out.entry(id).or_default().push(m);
            }
        }
        for v in out.values_mut() {
            v.sort_by_key(|m| (m.timestamp, m.version));
            v.dedup();
        }
        Ok(out)
    }

    /// Ids changed at times in `since..until`.
    pub fn changed_ids(&self, kind: Kind, since: Stamp, until: Stamp) -> Result<Vec<Id>> {
        if !self.snap.has_attic()? {
            return Err(super::Abort(NO_ATTIC.to_string()).into());
        }
        if since >= until {
            return Ok(Vec::new());
        }
        self.snap.changed_ids(kind, since, until, |n| {
            self.limits.check()?;
            if let Some(mem) = &self.limits.mem {
                // A growing Vec may reserve up to twice its length.
                mem.add(0, n as u64 * 2 * std::mem::size_of::<Id>() as u64)?;
            }
            Ok(())
        })
    }

    /// Meta data of elements; each chunk is decoded once, in parallel when
    /// there are many.
    pub fn meta(&self, kind: Kind, ids: &[Id]) -> Result<FxHashMap<Id, Meta>> {
        let chunks = self.snap.meta_chunks(kind, ids)?;
        self.meta_of(chunks, ids.len())
    }

    /// `meta` for elements in hand, given as (cell, id) with the cell of
    /// `Stored::cell`, in the order given (None: no meta data). An element
    /// and its meta data are stored under that cell, so the id index is
    /// not read (a bucket of 512 ids per lookup), and the answer needs no
    /// map: the elements are put in the order of the chunks (`by_cell`),
    /// which is the order the chunks give their records in. An element
    /// without meta data at its cell is looked up by the id index, as
    /// `meta` does.
    pub fn meta_in_order(&self, kind: Kind, elems: &[(Cell, Id)]) -> Result<Vec<Option<Meta>>> {
        let mut out: Vec<Option<Meta>> = vec![None; elems.len()];
        let order = by_cell(elems);
        let pairs: Vec<(Cell, Id)> = order.iter().map(|&i| elems[i as usize]).collect();
        if pairs.windows(2).any(|w| w[0] == w[1]) {
            // an element twice: no caller does that; the plain way
            let ids: Vec<Id> = elems.iter().map(|e| e.1).collect();
            let m = self.meta(kind, &ids)?;
            return Ok(ids.iter().map(|id| m.get(id).copied()).collect());
        }
        let chunks = self.snap.meta_chunks_at(kind, &pairs)?;
        // the run of `pairs` of each chunk; pairs before the first chunk of
        // the table are in none
        let mut start = pairs.len() - chunks.iter().map(|c| c.1.len()).sum::<usize>().min(pairs.len());
        let work: Vec<(&[u8], &[Id], std::ops::Range<usize>)> = chunks
            .iter()
            .map(|(v, ids)| {
                let r = start..start + ids.len();
                start = r.end;
                (*v, &ids[..], r)
            })
            .collect();
        let limits = &self.limits;
        let mut found = 0;
        super::par_run(&work, PAR_THRESHOLD, |(v, ids, r)| -> Result<(Vec<codec::MetaRec>, std::ops::Range<usize>)> {
            limits.check()?;
            Ok((codec::decode_meta(v, Pick::Ids(ids))?, r.clone()))
        }, |(recs, r)| {
            // records and pairs of a chunk come in the same order
            let mut j = r.start;
            for m in recs {
                let at = match (j..r.end).find(|&k| pairs[k].1 == m.id) {
                    Some(k) => k,
                    None => match r.clone().find(|&k| pairs[k].1 == m.id) {
                        Some(k) => k,
                        None => continue,
                    },
                };
                // a slot counts once: a second record of an id (a stale copy
                // in the chunk) must not stand in for a missing element
                let slot = &mut out[order[at] as usize];
                found += slot.is_none() as usize;
                *slot = Some(m.meta);
                j = at + 1;
            }
            Ok(())
        })?;
        if found < elems.len() {
            let rest: Vec<Id> = elems.iter().zip(&out).filter(|(_, m)| m.is_none()).map(|(e, _)| e.1).collect();
            let m = self.meta(kind, &rest)?;
            if !m.is_empty() {
                for (e, o) in elems.iter().zip(out.iter_mut()) {
                    if o.is_none() {
                        *o = m.get(&e.1).copied();
                    }
                }
            }
        }
        Ok(out)
    }

    fn meta_of(&self, chunks: Vec<(&[u8], Vec<Id>)>, n: usize) -> Result<FxHashMap<Id, Meta>> {
        let decode = |(v, want): &(&[u8], Vec<Id>)| -> Result<Vec<(Id, Meta)>> {
            Ok(codec::decode_meta(v, Pick::Ids(want))?.into_iter().map(|m| (m.id, m.meta)).collect())
        };
        let mut out = FxHashMap::with_capacity_and_hasher(n, Default::default());
        let limits = &self.limits;
        super::par_run(&chunks, PAR_THRESHOLD, |c| {
            limits.check()?;
            decode(c)
        }, |part| {
            out.extend(part);
            Ok(())
        })?;
        Ok(out)
    }

    pub fn user_name(&self, uid: u32) -> Result<Option<String>> {
        if let Some(n) = self.user_cache.borrow().get(&uid) {
            return Ok(n.clone());
        }
        let n = self.snap.user_name(uid)?;
        self.user_cache.borrow_mut().insert(uid, n.clone());
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn change_scan_obeys_query_limits() {
        let dir = std::env::temp_dir().join(format!("change-scan-limits-{}", std::process::id()));
        {
            let db = crate::store::Db::open(&dir).unwrap();
            let mut write = db.write().unwrap();
            write.enable_attic().unwrap();
            for id in 1..=4 {
                write.change_add(Kind::Node, 4097, id);
            }
            write.change_add(Kind::Node, 8193, 1);
            write.commit().unwrap();
            let snap = db.snapshot().unwrap();
            let mut f = Fetch::new(&snap);
            assert_eq!(f.changed_ids(Kind::Node, 4096, 8194).unwrap(), vec![1, 2, 3, 4]);

            f.limits.mem = Some(std::sync::Arc::new(MemBudget::new(u64::MAX, 16)));
            let err = f.changed_ids(Kind::Node, 4096, 8194).unwrap_err();
            assert!(err.is::<OutOfMemory>(), "{err:#}");

            f.limits.deadline = Some(std::time::Instant::now() - std::time::Duration::from_secs(1));
            let err = f.changed_ids(Kind::Node, 4096, 8194).unwrap_err();
            assert!(err.is::<Interrupted>(), "{err:#}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }


    /// rv-scan: `FirstPairs` passes every value its regex matches, for
    /// generated patterns: classes, POSIX classes, alternatives, groups,
    /// repeats, anchors, `.`, escapes, non-ASCII letters with special case
    /// rules, with and without `,i`.
    #[test]
    #[ignore = "randomized, about 3 s: cargo test --release --lib rv_first_pairs_generated_patterns -- --ignored"]
    fn rv_first_pairs_generated_patterns() {
        use super::super::filter::compile_regex;
        let mut x = 0x0123_4567_89ab_cdefu64;
        let mut next = |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 11) % n.max(1)
        };
        let alpha: Vec<char> = "abABsSkKiIıİüÜßẞſ\u{212a}ǅǆǄуУ日🙂. xé\u{301}01-\u{200d}‿\u{e48}_".chars().collect();
        let words = ["\\b", "\\<", "\\>", "\\w", "\\W", "\\B"];
        let posix = ["[[:alpha:]]", "[[:upper:]]", "[[:lower:]]", "[[:digit:]]", "[[:alnum:]]", "[[:space:]]", "[[:punct:]]"];
        let quant = ["", "", "", "?", "*", "+", "{2}", "{1,2}", "{0,1}"];
        fn esc(c: char) -> String {
            if ".[]()*+?{}|^$\\".contains(c) { format!("\\{c}") } else { c.to_string() }
        }
        let (mut with, mut checked, mut matched, mut wsub) = (0, 0u64, 0u64, 0u64);
        for round in 0..6000 {
            let mut pat = String::new();
            if next(4) == 0 {
                pat.push('^');
            }
            let atoms = 1 + next(4);
            let mut lits: Vec<char> = Vec::new();
            for _ in 0..atoms {
                let atom = match next(12) {
                    0 => ".".to_string(),
                    10 | 11 => words[next(words.len() as u64) as usize].to_string(),
                    1 => {
                        let neg = if next(4) == 0 { "^" } else { "" };
                        let cs: String = (0..1 + next(3)).map(|_| alpha[next(alpha.len() as u64) as usize]).filter(|c| !"[]^-\\".contains(*c)).collect();
                        if cs.is_empty() { "a".to_string() } else { format!("[{neg}{cs}]") }
                    }
                    2 => posix[next(posix.len() as u64) as usize].to_string(),
                    3 => {
                        let a: String = (0..1 + next(3)).map(|_| esc(alpha[next(alpha.len() as u64) as usize])).collect();
                        let b: String = (0..1 + next(3)).map(|_| esc(alpha[next(alpha.len() as u64) as usize])).collect();
                        format!("({a}|{b})")
                    }
                    _ => {
                        let c = alpha[next(alpha.len() as u64) as usize];
                        lits.push(c);
                        esc(c)
                    }
                };
                pat += &atom;
                pat += quant[next(quant.len() as u64) as usize];
            }
            if next(4) == 0 {
                pat.push('$');
            }
            for ci in [false, true] {
                let Ok(re) = compile_regex(&pat, ci) else { continue };
                let Some(pairs) = FirstPairs::of(&re) else { continue };
                with += 1;
                for k in 0..300 {
                    let len = next(7) as usize;
                    let mut v = String::new();
                    for _ in 0..len {
                        let c = if !lits.is_empty() && next(2) == 0 { lits[next(lits.len() as u64) as usize] } else { alpha[next(alpha.len() as u64) as usize] };
                        // case variants
                        match next(4) {
                            0 => v.extend(c.to_uppercase()),
                            1 => v.extend(c.to_lowercase()),
                            _ => v.push(c),
                        }
                    }
                    if k % 3 == 0 {
                        // the pattern text as a value, as far as it is literal
                        v = pat.chars().filter(|c| !".[]()*+?{}|^$\\:".contains(*c)).collect();
                    }
                    checked += 1;
                    if re.is_match(&v) {
                        matched += 1;
                        if words.iter().any(|w| pat.contains(*w)) && v.chars().any(|c| "\u{301}\u{200d}‿\u{e48}".contains(c)) {
                            wsub += 1;
                        }
                        assert!(pairs.may_match(v.as_bytes()), "round {round}: {pat:?} (ci {ci}) matches {v:?}");
                        assert!(value_passes(&re, Some(&pairs), v.as_bytes()));
                    }
                }
            }
        }
        eprintln!("{with} patterns with pairs, {matched} of {checked} values matched, {wsub} with word boundaries and word-difference characters");
        assert!(with > 1000 && matched > 20_000 && wsub > 50, "{with} patterns with pairs, {matched} of {checked} values matched, {wsub} word");
    }

    /// Per-query caches and lists held while reading stay in the memory
    /// estimate across statements and mem scopes (`MemBudget::keep`).
    #[test]
    fn caches_and_held_lists_stay_counted() {
        use std::sync::atomic::Ordering::Relaxed;
        let m = std::sync::Arc::new(MemBudget::new(u64::MAX, 1000));
        let bytes = || m.bytes.load(Relaxed);
        assert!(m.keep(300));
        // a reset (after a statement) keeps the caches counted
        m.reset(0, 100);
        assert_eq!(bytes(), 400);
        let l = Limits { mem: Some(m.clone()), ..Default::default() };
        {
            // a scope gives back what was decoded in it, not what a cache took
            let _s = l.mem_scope();
            m.add(0, 200).unwrap();
            m.rekeep(300, 350);
        }
        assert_eq!(bytes(), 450);
        assert!(l.hold(600).is_none(), "no room: nothing held");
        assert_eq!(bytes(), 450);
        {
            let _h = l.hold(500).unwrap();
            assert_eq!(bytes(), 950);
            m.reset(0, 100);
            assert_eq!(bytes(), 950);
        }
        assert_eq!(bytes(), 450);
        m.unkeep(350);
        assert_eq!((bytes(), m.kept.load(Relaxed)), (100, 0));
        assert!(Limits::default().hold(u64::MAX).is_some(), "no budget: no limit");
    }

    /// rv-scan: after diffs that move nodes (to other tiles, across the
    /// antimeridian), create nodes that ways waited for, delete nodes and
    /// change ways and relations: (1) the meta data of every element lies
    /// at its cell, as `meta_in_order` assumes, and `meta_in_order` gives
    /// what `meta` gives; (2) `ways_with_nodes` with its box test gives the
    /// ways that use the nodes; (3) `check_ways` finds no problem.
    #[test]
    fn rv_meta_cells_and_way_boxes_after_diffs() {
        use std::io::BufReader;
        let dir = std::env::temp_dir().join(format!("rv-meta-diffs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let m = |v: u64| format!("version=\"{v}\" timestamp=\"2020-0{}-01T00:00:00Z\" changeset=\"{}\" uid=\"{}\" user=\"u{}\"", 1 + v % 9, 100 + v, 1 + v % 7, 1 + v % 7);
        let mut osm = String::from("<osm version=\"0.6\">\n");
        // 40 x 40 nodes on tile borders and inside tiles near (47, 8); a few near the antimeridian
        let tile_lat = 180.0 / 65536.0;
        let tile_lon = 360.0 / 65536.0;
        let mut id = 0u64;
        for i in 0..40 {
            for j in 0..40 {
                id += 1;
                let (lat, lon) = (47.0 + (i / 2) as f64 * tile_lat + if i % 2 == 0 { 1e-7 } else { tile_lat - 1e-7 }, 8.0 + (j / 2) as f64 * tile_lon + if j % 2 == 0 { 1e-7 } else { tile_lon - 1e-7 });
                osm += &format!("<node id=\"{id}\" {} lat=\"{lat:.7}\" lon=\"{lon:.7}\"/>\n", m(id));
            }
        }
        for k in 0..20u64 {
            osm += &format!("<node id=\"{}\" {} lat=\"{:.7}\" lon=\"{:.7}\"/>\n", 2000 + k, m(k), -16.5 + k as f64 * 0.01, if k % 2 == 0 { 179.9999 } else { -179.9999 });
        }
        // ways: rows, columns, with missing nodes (ids 5000+), one of missing nodes only
        let mut wid = 0u64;
        let mut ways: Vec<Vec<u64>> = Vec::new();
        for i in 0..40u64 {
            ways.push((0..40).map(|j| 1 + i * 40 + j).collect());
            ways.push((0..40).map(|j| 1 + j * 40 + i).collect());
        }
        for k in 0..30u64 {
            ways.push(vec![1 + k * 37 % 1600, 5000 + k, 1 + (k * 53 + 7) % 1600]);
        }
        ways.push(vec![6000, 6001, 6002]);
        ways.push((2000..2020).collect());
        for nds in &ways {
            wid += 1;
            let nd: String = nds.iter().map(|n| format!("<nd ref=\"{n}\"/>")).collect();
            osm += &format!("<way id=\"{wid}\" {}>{nd}<tag k=\"highway\" v=\"path\"/></way>\n", m(wid));
        }
        for r in 1..=60u64 {
            let mem = match r % 4 {
                0 => format!("<member type=\"way\" ref=\"{}\" role=\"\"/><member type=\"node\" ref=\"{}\" role=\"x\"/>", r, r * 13),
                1 => format!("<member type=\"node\" ref=\"{}\" role=\"\"/><member type=\"node\" ref=\"{}\" role=\"\"/>", 5000 + r, r * 7),
                2 => format!("<member type=\"relation\" ref=\"{}\" role=\"\"/>", r + 1),
                _ => String::new(),
            };
            osm += &format!("<relation id=\"{r}\" {}>{mem}<tag k=\"type\" v=\"route\"/></relation>\n", m(r));
        }
        let file = dir.join("in.osm");
        std::fs::write(&file, osm + "</osm>\n").unwrap();
        let db = crate::store::Db::open(&dir.join("db")).unwrap();
        crate::import::import_file(&db, &file, &mut Default::default()).unwrap();
        let apply = |body: String| {
            let b = format!("<osmChange version=\"0.6\">\n{body}</osmChange>\n");
            let mut t = db.write().unwrap();
            let mut r = crate::import::ImportReport::default();
            crate::import::apply_reader(&mut t, BufReader::new(b.as_bytes()), &mut r).unwrap();
            assert!(r.skipped.is_empty(), "{:?}", r.skipped);
            t.commit().unwrap();
        };
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 11) % n.max(1)
        };
        fn at_cells<T: Stored>(f: &Fetch, all: &[T]) -> usize {
            let mut pairs: Vec<(Cell, Id)> = all.iter().map(|e| (e.cell(), e.id())).collect();
            pairs.sort_unstable();
            let mut found = 0;
            for (v, ids) in f.snap.meta_chunks_at(T::KIND, &pairs).unwrap() {
                let recs = codec::decode_meta(v, Pick::Ids(&ids)).unwrap();
                for r in &recs {
                    // the record lies at the cell of its element
                    if pairs.binary_search(&(r.cell, r.id)).is_ok() {
                        found += 1;
                    }
                }
            }
            found
        }
        let check = |round: usize, next: &mut dyn FnMut(u64) -> u64| {
            let snap = db.snapshot().unwrap();
            let f = Fetch::new(&snap);
            let nodes = f.all::<Node>(|_| true).unwrap();
            let ways = f.all::<Way>(|_| true).unwrap();
            let rels = f.all::<Relation>(|_| true).unwrap();
            assert_eq!(at_cells(&f, &nodes), nodes.len(), "round {round}: nodes");
            assert_eq!(at_cells(&f, &ways), ways.len(), "round {round}: ways");
            assert_eq!(at_cells(&f, &rels), rels.len(), "round {round}: relations");
            fn same<T: Stored>(f: &Fetch, all: &[T], round: usize) {
                let elems: Vec<(Cell, Id)> = all.iter().map(|e| (e.cell(), e.id())).collect();
                let ids: Vec<Id> = all.iter().map(|e| e.id()).collect();
                let map = f.meta(T::KIND, &ids).unwrap();
                let want: Vec<Option<Meta>> = ids.iter().map(|id| map.get(id).copied()).collect();
                assert!(want.iter().all(|m| m.is_some()), "round {round}");
                assert_eq!(f.meta_in_order(T::KIND, &elems).unwrap(), want, "round {round}");
            }
            same(&f, &nodes, round);
            same(&f, &ways, round);
            same(&f, &rels, round);
            for k in 0..30 {
                let step = 1 + next(if k % 2 == 0 { 5 } else { 300 });
                let sub: Vec<(Id, Pt)> = nodes.iter().filter(|_| next(step) == 0).map(|n| (n.id, n.pos)).collect();
                let set: FxHashSet<Id> = sub.iter().map(|s| s.0).collect();
                let want: Vec<Id> = ways.iter().filter(|w| w.nodes.iter().any(|n| set.contains(n))).map(|w| w.id).collect();
                let got: Vec<Id> = f.ways_with_nodes(&sub).unwrap().iter().map(|w| w.id).collect();
                assert_eq!(got, want, "round {round} subset {k}");
            }
            // (4) node reads by way boxes (`nodes_near`) give what the id
            // index gives, for the boxes of the ways, for pieces of ways with
            // boxes of their nodes (which the dense reads take: the stored
            // ways span 20 tiles), also with a third of their nodes not
            // wanted (held by a union), and for a box that holds none of the
            // nodes; and the cells of ways, kept between lookups, are those
            // of the index.
            let pos: FxHashMap<Id, Pt> = nodes.iter().map(|n| (n.id, n.pos)).collect();
            let cells = Fetch::new(&snap);
            let dense = DENSE_READS.get();
            for k in 0..16 {
                let pick: Vec<&Way> = ways.iter().filter(|_| next(if k % 4 == 0 { 1 } else { 3 }) == 0).collect();
                let pieces: Vec<Way> = pick
                    .iter()
                    .flat_map(|w| w.nodes.chunks(4))
                    .map(|nds| {
                        let mut bbox = Rect::EMPTY;
                        for p in nds.iter().filter_map(|n| pos.get(n)) {
                            bbox.extend(*p);
                        }
                        Way { id: 0, nodes: nds.to_vec(), tags: Default::default(), bbox, idx: 0, missing: false, expires: NOW }
                    })
                    .collect();
                let mut ids: Vec<Id> = pick.iter().flat_map(|w| w.nodes.iter().copied()).collect();
                // scattered nodes, deleted ones and ids of no node
                ids.extend((0..next(300)).map(|_| 1 + next(7000)));
                ids.sort_unstable();
                ids.dedup();
                if k % 4 == 3 {
                    ids = ids.into_iter().filter(|_| next(3) != 0).collect();
                }
                let want = Fetch::new(&snap).by_ids::<Node>(&ids).unwrap();
                let far = Way { id: 0, nodes: ids.clone(), tags: Default::default(), bbox: Rect { y0: 1 << 30, x0: 1 << 30, y1: (1 << 30) + 70_000, x1: (1 << 30) + 70_000 }, idx: 0, missing: false, expires: NOW };
                let ways: Vec<&Way> = match k % 4 {
                    0 => pick.clone(),
                    1 | 3 => pieces.iter().collect(),
                    _ => vec![&far],
                };
                assert_eq!(Fetch::new(&snap).nodes_near(&ids, &ways, k % 4 == 2).unwrap(), want, "round {round} pick {k}");
                let mut wids: Vec<Id> = pick.iter().map(|w| w.id).collect();
                wids.extend((0..next(20)).map(|_| 1 + next(200)));
                assert_eq!(cells.cells_of(Kind::Way, &wids).unwrap(), snap.cells_of(Kind::Way, &wids).unwrap(), "round {round} pick {k}");
                // the memory estimate holds the table of the cache; without
                // room for it the cache does not grow, and the cells are the same
                let mut counted = Fetch::new(&snap);
                counted.limits.mem = Some(std::sync::Arc::new(MemBudget::new(u64::MAX, 1 << 30)));
                assert_eq!(counted.cells_of(Kind::Way, &wids).unwrap(), snap.cells_of(Kind::Way, &wids).unwrap(), "round {round} pick {k}");
                let kept = counted.limits.mem.as_ref().unwrap().kept.load(std::sync::atomic::Ordering::Relaxed);
                assert_eq!(kept, cell_table_bytes(counted.cells.borrow().capacity()), "round {round} pick {k}");
                assert_eq!(kept, counted.cells_bytes.get());
                let mut tight = Fetch::new(&snap);
                tight.limits.mem = Some(std::sync::Arc::new(MemBudget::new(u64::MAX, 0)));
                assert_eq!(tight.cells_of(Kind::Way, &wids).unwrap(), snap.cells_of(Kind::Way, &wids).unwrap(), "round {round} pick {k}");
                assert!(tight.cells.borrow().is_empty());
                // the places of ways near a box by the chunk heads of its
                // cells are those by the index (boxes from a point to all
                // of the data, and one over the antimeridian)
                let span = [1u32 << 12, 1 << 16, 1 << 20, 1 << 26][k % 4];
                let p = nodes[next(nodes.len() as u64) as usize].pos;
                let rect = Rect { y0: p.y.saturating_sub(span), x0: p.x.saturating_sub(span), y1: p.y.saturating_add(span), x1: p.x.saturating_add(span) };
                let rects = if k % 8 == 7 { vec![Rect { x0: u32::MAX - 1000, ..rect }, Rect { x1: 1000, ..rect }] } else { vec![rect] };
                let near = |b: &Rect| b.may_cross() || rects.iter().any(|r| r.intersects(b));
                let all: Vec<Id> = ways.iter().map(|w| w.id).chain((0..next(20)).map(|_| 1 + next(200))).collect();
                let mut want = Fetch::new(&snap).cells_near(Kind::Way, &all, &rects, near).unwrap();
                REGION_ALWAYS.set(true);
                let mut got = Fetch::new(&snap).cells_near(Kind::Way, &all, &rects, near).unwrap();
                REGION_ALWAYS.set(false);
                want.sort_unstable();
                got.sort_unstable();
                assert_eq!(got, want, "round {round} pick {k}");
            }
            assert!(DENSE_READS.get() > dense, "round {round}: no dense read");
            drop(f);
            drop(snap);
            let (_, problems) = crate::update::check::check_ways(&db, 0, 1).unwrap();
            assert!(problems.is_empty(), "round {round}: {problems:?}");
        };
        check(0, &mut next);
        for round in 1..=6 {
            let mut body = String::from("<modify>\n");
            let mut v = 10 + round as u64;
            // nodes moved: a little, to another tile, far away, over the antimeridian
            for _ in 0..60 {
                let n = 1 + next(1600);
                v += 1;
                let (lat, lon) = match next(4) {
                    0 => (47.0 + next(40) as f64 * tile_lat * 0.5 + 1e-7, 8.0 + next(40) as f64 * tile_lon * 0.5 + 1e-7),
                    1 => (47.0 + next(1000) as f64 * 0.001, 8.0 + next(1000) as f64 * 0.001),
                    2 => (-33.0 + next(100) as f64 * 0.01, 151.0 + next(100) as f64 * 0.01),
                    _ => (-16.4, if next(2) == 0 { 179.99999 } else { -179.99999 }),
                };
                body += &format!("<node id=\"{n}\" {} lat=\"{lat:.7}\" lon=\"{lon:.7}\"/>\n", m(v));
            }
            for k in 0..20u64 {
                if next(2) == 0 {
                    let n = 2000 + k;
                    body += &format!("<node id=\"{n}\" {} lat=\"-16.5\" lon=\"{:.7}\"/>\n", m(v + k), if next(2) == 0 { 179.99 } else { -179.99 });
                }
            }
            // nodes that ways and relations waited for
            for _ in 0..5 {
                let n = 5000 + next(70);
                body += &format!("<node id=\"{n}\" {} lat=\"{:.7}\" lon=\"{:.7}\"/>\n", m(v), 46.0 + next(100) as f64 * 0.02, 7.0 + next(100) as f64 * 0.02);
            }
            if round == 3 {
                body += &format!("<node id=\"6001\" {} lat=\"10.0\" lon=\"10.0\"/>\n", m(v));
            }
            // ways with other nodes
            for _ in 0..10 {
                let w = 1 + next(wid);
                let nd: String = (0..2 + next(5)).map(|_| format!("<nd ref=\"{}\"/>", if next(5) == 0 { 5000 + next(70) } else { 1 + next(1600) })).collect();
                body += &format!("<way id=\"{w}\" {}>{nd}<tag k=\"highway\" v=\"track\"/></way>\n", m(v));
            }
            // relations with other members
            for _ in 0..5 {
                let r = 1 + next(60);
                body += &format!("<relation id=\"{r}\" {}><member type=\"way\" ref=\"{}\" role=\"\"/><tag k=\"type\" v=\"route\"/></relation>\n", m(v), 1 + next(wid));
            }
            body += "</modify>\n<delete>\n";
            for _ in 0..5 {
                body += &format!("<node id=\"{}\" {}/>\n", 1 + next(1600), m(v + 1));
            }
            body += "</delete>\n";
            apply(body);
            check(round, &mut next);
        }
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A value the regex matches passes its `FirstPairs`, for patterns with
    /// and without `,i`, classes, alternatives, anchors and non-ASCII letters;
    /// patterns whose matches may start with anything have none.
    #[test]
    fn first_pairs_pass_every_match() {
        use super::super::filter::compile_regex;
        let words = ["Dead Sea", "dead sea", "DEAD SEA", "Red Sea", "Zürich", "ZÜRICH", "zürich", "Bahnhofstrasse", "bahnhof", "Rue de la Paix", "RUE", "rue", "Mini", "MINI", "mını", "İstanbul", "istanbul", "ISTANBUL", "Kelvin", "\u{212a}elvin", "ſea", "улица Ленина", "УЛИЦА", "a", "ab", "", "x", "Straße", "STRASSE", "ǅ", "ǆ", "Ǆ"];
        let mut values: Vec<String> = words.iter().map(|w| w.to_string()).collect();
        for a in words {
            for b in words {
                values.push(format!("{a} {b}"));
                values.push(format!("{a}{b}"));
            }
        }
        let patterns = ["Dead Sea", "dead", "Sea$", "^Red", "(Bahnhof|Station)", "Zürich", "rue", "Mini", "istanbul", "kelvin", "sea", "улица", "str(a|ä)(ss|ß)e", "[Dd]ead", "D.ad", "ea", "x?Sea", "a*b", ".*Sea", "^$", "S", "ǆ", "Straße", "[[:alpha:]]+ Sea", "(Dead|Red) Sea"];
        let mut with = 0;
        let mut dropped = 0;
        for p in patterns {
            for ci in [false, true] {
                let re = compile_regex(p, ci).unwrap();
                let Some(pairs) = FirstPairs::of(&re) else { continue };
                with += 1;
                for v in &values {
                    if re.is_match(v) {
                        assert!(pairs.may_match(v.as_bytes()), "{p} (ci {ci}) matches {v:?}");
                    } else if !pairs.may_match(v.as_bytes()) {
                        dropped += 1;
                    }
                    assert_eq!(value_passes(&re, Some(&pairs), v.as_bytes()), re.is_match(v));
                }
            }
        }
        assert!(with >= 20 && dropped > 10_000, "{with} patterns with pairs, {dropped} values dropped");
        for p in [".*Sea", "a*b", "S", "^$", "[[:alpha:]]+ Sea"] {
            assert!(FirstPairs::of(&compile_regex(p, false).unwrap()).is_none(), "{p}");
        }
    }

    /// `by_cell` gives the order of sorting the pairs, for ids that ascend
    /// (a set), that do not (`out qt`), and for many and few cells.
    #[test]
    fn by_cell_orders_as_a_sort() {
        let mut x = 0x2545_f491_4f6c_dd1du64;
        let mut next = |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 11) % n
        };
        for round in 0..400 {
            let n = next(if round % 20 == 0 { 5000 } else { 60 }) as usize;
            let cells = 1 + next(if round % 3 == 0 { 3 } else { 300 });
            let mut elems: Vec<(Cell, Id)> = Vec::new();
            let mut id = 0;
            for _ in 0..n {
                id += 1 + next(50);
                let c = next(cells) as u32;
                let cell = if c % 7 == 0 { Cell { level: (c % 16) as u8, code: c << 8 } } else { Cell::tile(c) };
                elems.push((cell, id));
            }
            if round % 4 == 1 {
                // not by id
                for i in (1..elems.len()).rev() {
                    elems.swap(i, next(i as u64 + 1) as usize);
                }
            }
            let got: Vec<(Cell, Id)> = by_cell(&elems).into_iter().map(|i| elems[i as usize]).collect();
            let mut want = elems.clone();
            want.sort_unstable();
            assert_eq!(got, want, "round {round}");
        }
    }

    /// `meta_in_order` gives the meta data `meta` finds, in the order
    /// asked, for elements in any order, with unknown ids, and with cells
    /// that are not those of the elements (the id index answers then).
    #[test]
    fn meta_in_order_as_meta() {
        let dir = std::env::temp_dir().join(format!("fetch-meta-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut osm = String::from("<osm version=\"0.6\">\n");
        let n = 30_000u64;
        for i in 0..n {
            osm += &format!(
                "<node id=\"{}\" version=\"{}\" timestamp=\"2020-01-{:02}T00:00:{:02}Z\" changeset=\"{}\" uid=\"{}\" user=\"u{}\" lat=\"{:.5}\" lon=\"{:.5}\"/>\n",
                i + 1,
                1 + i % 5,
                1 + i % 28,
                i % 60,
                1000 + i / 7,
                1 + i % 40,
                1 + i % 40,
                47.0 + (i % 300) as f64 * 0.001,
                8.0 + (i / 300) as f64 * 0.001
            );
        }
        for w in 0..2000u64 {
            let len = 2 + w % 9 + if w % 100 == 0 { 250 } else { 0 };
            osm += &format!("<way id=\"{}\" version=\"{}\" timestamp=\"2021-02-03T04:05:06Z\" changeset=\"{}\" uid=\"7\" user=\"u7\">", w + 1, 1 + w % 3, 5000 + w);
            for k in 0..len {
                osm += &format!("<nd ref=\"{}\"/>", 1 + (w * 13 + k * (1 + w % 3)) % n);
            }
            osm += "<tag k=\"highway\" v=\"path\"/></way>\n";
        }
        for r in 0..300u64 {
            osm += &format!("<relation id=\"{}\" version=\"2\" timestamp=\"2022-03-04T05:06:07Z\" changeset=\"{}\" uid=\"9\" user=\"u9\">", r + 1, 9000 + r);
            for k in 0..1 + r % 5 {
                osm += &format!("<member type=\"way\" ref=\"{}\" role=\"\"/>", 1 + (r * 7 + k) % 2000);
            }
            osm += "<tag k=\"type\" v=\"route\"/></relation>\n";
        }
        let file = dir.join("in.osm");
        std::fs::write(&file, osm + "</osm>\n").unwrap();
        let db = crate::store::Db::open(&dir.join("db")).unwrap();
        crate::import::import_file(&db, &file, &mut Default::default()).unwrap();
        let snap = db.snapshot().unwrap();
        let f = Fetch::new(&snap);
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 11) % n
        };
        fn check<T: Stored>(f: &Fetch, all: &[T], next: &mut impl FnMut(u64) -> u64) {
            assert!(all.len() > 100);
            for round in 0..40 {
                let step = 1 + next(if round % 2 == 0 { 3 } else { 200 });
                let mut elems: Vec<(Cell, Id)> = all.iter().filter(|_| next(step) == 0).map(|e| (e.cell(), e.id())).collect();
                if round % 5 == 1 {
                    // ids that do not exist, and elements under another cell
                    for _ in 0..10 {
                        elems.push((Cell::tile(next(1 << 30) as u32), 1_000_000 + next(1000)));
                    }
                    for e in elems.iter_mut().step_by(7) {
                        e.0 = Cell::tile(next(1 << 30) as u32);
                    }
                    elems.sort_unstable_by_key(|e| e.1);
                    elems.dedup_by_key(|e| e.1);
                }
                if round % 5 == 2 {
                    for i in (1..elems.len()).rev() {
                        elems.swap(i, next(i as u64 + 1) as usize);
                    }
                }
                if round % 5 == 3 && !elems.is_empty() {
                    // an element twice
                    elems.push(elems[0]);
                }
                let ids: Vec<Id> = elems.iter().map(|e| e.1).collect();
                let map = f.meta(T::KIND, &ids).unwrap();
                let want: Vec<Option<Meta>> = ids.iter().map(|id| map.get(id).copied()).collect();
                assert_eq!(f.meta_in_order(T::KIND, &elems).unwrap(), want, "round {round}");
                if round % 5 == 0 {
                    assert!(want.iter().all(|m| m.is_some()));
                }
            }
        }
        check(&f, &f.all::<Node>(|_| true).unwrap(), &mut next);
        check(&f, &f.all::<Way>(|_| true).unwrap(), &mut next);
        check(&f, &f.all::<Relation>(|_| true).unwrap(), &mut next);
        drop(snap);
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A decode on the pool (`par_run`) stops at the deadline, at a cancel
    /// and at the memory limit of the query, with the error of that limit,
    /// alone on the pool and beside the long section of another query.
    #[test]
    fn decode_stops_at_the_limits_on_the_pool() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::{Relaxed, SeqCst}};
        use std::sync::Arc;
        let dir = std::env::temp_dir().join(format!("fetch-limits-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut osm = String::from("<osm version=\"0.6\">\n");
        for i in 0..20_000u64 {
            // a long tag value that does not compress: about 50 nodes a chunk
            let v: String = (0..20u64).map(|k| format!("{:016x}", (i * 31 + k).wrapping_mul(0x9E37_79B9_7F4A_7C15))).collect();
            osm += &format!("<node id=\"{}\" lat=\"{:.4}\" lon=\"{:.4}\"><tag k=\"k\" v=\"{v}\"/></node>\n", i + 1, -80.0 + (i % 400) as f64 * 0.4, -170.0 + (i / 400) as f64 * 0.4);
        }
        let file = dir.join("in.osm");
        std::fs::write(&file, osm + "</osm>\n").unwrap();
        let db = crate::store::Db::open(&dir.join("db")).unwrap();
        crate::import::import_file(&db, &file, &mut Default::default()).unwrap();
        let snap = db.snapshot().unwrap();
        let chunks = snap.all_chunks(Kind::Node).unwrap().len();
        assert!(chunks >= 100, "{chunks} chunks");
        let per = Fetch::new(&snap).all::<Node>(|_| true).unwrap()[0].mem_size().1;
        let stop = AtomicBool::new(false);
        std::thread::scope(|s| {
            for beside in [false, true] {
                if beside {
                    s.spawn(|| {
                        while !stop.load(SeqCst) {
                            let items: Vec<u64> = (0..4000).collect();
                            crate::exec::par_map(&items, 2, |&x| {
                                std::thread::sleep(std::time::Duration::from_micros(200));
                                x
                            });
                        }
                    });
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                let mut f = Fetch::new(&snap);
                assert_eq!(f.all::<Node>(|_| true).unwrap().len(), 20_000);
                let seen = AtomicUsize::new(0);
                let count = |_: &Node| {
                    seen.fetch_add(1, Relaxed);
                    true
                };
                f.limits.deadline = Some(std::time::Instant::now() - std::time::Duration::from_millis(1));
                let e = f.all::<Node>(count).unwrap_err();
                assert!(e.downcast_ref::<Interrupted>().is_some(), "{e}");
                assert_eq!(seen.swap(0, Relaxed), 0, "decoded after the deadline (beside: {beside})");
                f.limits.deadline = None;
                f.limits.cancel = Some(Arc::new(AtomicBool::new(true)));
                let e = f.all::<Node>(count).unwrap_err();
                assert!(e.downcast_ref::<Interrupted>().is_some(), "{e}");
                assert_eq!(seen.swap(0, Relaxed), 0, "decoded after the cancel (beside: {beside})");
                f.limits.cancel = None;
                // room for about 100 nodes
                f.limits.mem = Some(Arc::new(MemBudget::new(u64::MAX, 100 * per)));
                let e = f.all::<Node>(count).unwrap_err();
                assert!(e.downcast_ref::<OutOfMemory>().is_some(), "{e}");
                let n = seen.swap(0, Relaxed);
                assert!(n < 1000, "{n} nodes decoded with room for 100 (beside: {beside})");
            }
            stop.store(true, SeqCst);
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A key alone lists every element that has it: the list counts
    /// against the memory limit of the query, on one thread and on several.
    #[test]
    fn tag_index_candidates_count_against_the_memory_limit() {
        let dir = std::env::temp_dir().join(format!("fetch-candidates-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut osm = String::from("<osm version=\"0.6\">\n");
        for i in 1..=5000u64 {
            osm += &format!("<node id=\"{i}\" lat=\"{:.4}\" lon=\"{:.4}\"><tag k=\"k\" v=\"v{}\"/></node>\n", 10.0 + (i % 70) as f64 * 0.01, 20.0 + (i / 70) as f64 * 0.01, i % 50);
        }
        let file = dir.join("in.osm");
        std::fs::write(&file, osm + "</osm>\n").unwrap();
        let db = crate::store::Db::open(&dir.join("db")).unwrap();
        crate::import::import_file(&db, &file, &mut Default::default()).unwrap();
        let snap = db.snapshot().unwrap();
        let mut f = Fetch::new(&snap);
        let t = TagFilter::HasKey("k".into());
        for par in [false, true] {
            // more than one value: the scan on several threads
            PAR_SCAN_VALUES.set(par.then_some(1));
            PAR_SCANS.set(0);
            f.limits.mem = Some(std::sync::Arc::new(MemBudget::new(u64::MAX, 1 << 30)));
            assert_eq!(f.tag_candidates(Kind::Node, &t, None).unwrap().len(), 5000);
            assert_eq!(f.tag_candidates_in(Kind::Node, &t, None, usize::MAX).unwrap().unwrap().len(), 5000);
            assert_eq!(PAR_SCANS.get() > 0, par);
            // room for 1000 pairs
            for run in 0..2 {
                f.limits.mem = Some(std::sync::Arc::new(MemBudget::new(u64::MAX, 1000 * PAIR_BYTES)));
                let r = if run == 0 { f.tag_candidates(Kind::Node, &t, None).map(|p| p.len()) } else { f.tag_candidates_in(Kind::Node, &t, None, usize::MAX).map(|p| p.map_or(0, |p| p.len())) };
                match r {
                    Err(e) => assert!(e.downcast_ref::<OutOfMemory>().is_some(), "{e}"),
                    Ok(n) => panic!("{n} candidates read with room for 1000 (several threads: {par})"),
                }
            }
        }
        PAR_SCAN_VALUES.set(None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Whether a cell may hold an element of the kind that meets one of the
    /// rectangles: its tile (nodes) or its loose extent (ways, relations).
    fn cell_meets(kind: Kind, c: Cell, rects: &[Rect]) -> bool {
        let ext = if kind == Kind::Node {
            let (ty, tx) = crate::geo::unmorton(c.code);
            Rect { y0: ty << 16, x0: tx << 16, y1: (ty << 16) | 0xffff, x1: (tx << 16) | 0xffff }
        } else {
            c.loose_rect()
        };
        rects.iter().any(|r| !r.is_empty() && ext.intersects(r))
    }

    /// Cells of the ranges for a check: the first, middle and last of each.
    fn sample_cells(ranges: &[CodeRange]) -> Vec<Cell> {
        let mut out = Vec::new();
        for r in ranges {
            let mask = if r.level == 0 { u32::MAX } else { (1u32 << (2 * (16 - r.level as u32))) - 1 };
            for code in [r.lo, r.lo + (r.hi - r.lo) / 2, r.hi] {
                out.push(Cell { level: r.level, code: code & !mask });
            }
        }
        out
    }

    /// The ranges of an area near a clause hold the cell of every box (way,
    /// relation) and point (node) that meets both: random boxes and points
    /// against random areas near one box, two boxes on either side of the
    /// antimeridian, and ten rectangles (taken as their bounding box).
    #[test]
    fn ranges_near_hold_what_meets_both() {
        use crate::geo::{anchor_cell, cell_at, cell_in_ranges};
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut rnd = move |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) % n.max(1)
        };
        let spread = 400u64 << 16;
        let (mut hits, mut smaller) = (0, 0);
        for case in 0..30u64 {
            // around the antimeridian (x near 0 and u32::MAX) or not
            let (cy, cx) = if case % 3 == 1 { (0x6000_0000u64, 0u64) } else { (0x6000_0000, 0x7000_0000) };
            let at = |dy: u64, dx: u64| ((cy + dy) as u32, (cx as u32).wrapping_add(dx as u32).wrapping_sub((spread / 2) as u32));
            let mut rect = |size: u64| {
                let (y0, x0) = at(rnd(spread), rnd(spread));
                let (h, w) = (rnd(size + 1), rnd(size + 1));
                Rect { y0, x0, y1: (y0 as u64 + h).min(u32::MAX as u64) as u32, x1: (x0 as u64 + w).min(u32::MAX as u64) as u32 }
            };
            let area: Vec<Rect> = (0..(40 + case * 10)).map(|k| rect([1 << 16, 10 << 16, 60 << 16][(k % 3) as usize])).collect();
            let near: Vec<Rect> = match case % 3 {
                0 => vec![rect(20 << 16)],
                1 => vec![Rect { y0: 0x6000_0000, x0: u32::MAX - (30 << 16), y1: 0x6000_0000 + (100 << 16), x1: u32::MAX }, Rect { y0: 0x6000_0000, x0: 0, y1: 0x6000_0000 + (100 << 16), x1: 30 << 16 }],
                _ => (0..10).map(|_| rect(30 << 16)).collect(),
            };
            let (ways, nodes) = (ranges_near(Kind::Way, &area, &near), ranges_near(Kind::Node, &area, &near));
            if ways.len() < ranges_for(Kind::Way, &area).len() {
                smaller += 1;
            }
            let meets = |set: &[Rect], b: &Rect| set.iter().any(|r| r.intersects(b));
            for k in 0..4000u64 {
                let b = rect([0, 1 << 12, 1 << 16, 5 << 16, 1 << 20, 1 << 24, 1 << 27][(k % 7) as usize]);
                if meets(&near, &b) && meets(&area, &b) {
                    hits += 1;
                    assert!(cell_in_ranges(anchor_cell(&b), &ways), "case {case}: {b:?}");
                }
                let p = Rect::point(Pt { y: b.y0, x: b.x0 });
                if meets(&near, &p) && meets(&area, &p) {
                    assert!(cell_in_ranges(cell_at(MAX_LEVEL, Pt { y: p.y0, x: p.x0 }), &nodes), "case {case}: {p:?}");
                }
            }
        }
        assert!(hits > 5000, "{hits}");
        // a box of 20 tiles in an area of 2^12 tiles reads a part of its ranges
        assert!(smaller >= 10, "{smaller}");
    }

    /// Many rectangles give the cells that meet them, within the cell ranges
    /// of each one computed alone (which takes nodes whole when a depth has
    /// many): points, small and larger rectangles, at the edges of the key
    /// space, and the tiles of an area on a grid offset from the cells.
    #[test]
    fn tile_runs_keep_the_ranges() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut rnd = move |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) % n
        };
        let one_by_one = |kind: Kind, rects: &[Rect]| {
            let mut r = Vec::new();
            for rect in rects {
                r.extend(if kind == Kind::Node { tile_ranges(rect) } else { loose_ranges(rect) });
            }
            merge_ranges(r)
        };
        let mut cases: Vec<Vec<Rect>> = Vec::new();
        for case in 0..40u64 {
            // a cluster of 40 tiles, or the whole key space
            let (y, x, spread) = match case % 4 {
                0 => (0x6000_0000, 0x7000_0000, 40u64 << 16),
                1 => (0, 0, 40 << 16),
                2 => (u32::MAX - (40 << 16), u32::MAX - (40 << 16), 40 << 16),
                _ => (0, 0, u32::MAX as u64),
            };
            let mut rects = Vec::new();
            for k in 0..(33 + rnd(400)) {
                let size = [0, 1 << 12, 3 << 16, 10 << 16, 300 << 16][(k % 5) as usize];
                let (y0, x0) = (y as u64 + rnd(spread), x as u64 + rnd(spread));
                let y1 = (y0 + rnd(size + 1)).min(u32::MAX as u64);
                let x1 = (x0 + rnd(size + 1)).min(u32::MAX as u64);
                rects.push(Rect { y0: y0 as u32, x0: x0 as u32, y1: y1 as u32, x1: x1 as u32 });
            }
            rects.push(Rect::EMPTY);
            cases.push(rects);
        }
        // 2000 points in 40 x 40 tiles: at most 20 runs a row
        let points: Vec<Rect> = (0..2000).map(|_| Rect::point(Pt { y: 0x6000_0000 + rnd(40 << 16) as u32, x: 0x7000_0000 + rnd(40 << 16) as u32 })).collect();
        assert!(tile_runs(&points).len() <= 800);
        cases.push(points);
        // the tiles of an area (2^20 wide, offset from the cells) with holes
        let mut area = Vec::new();
        for ty in 0..30u32 {
            for tx in 0..30u32 {
                if rnd(5) > 0 {
                    let (y0, x0) = (0x6008_9680 + (ty << 20), 0x7003_0000 + (tx << 20));
                    area.push(Rect { y0, x0, y1: y0 + 0xfffff, x1: x0 + 0xfffff });
                }
            }
        }
        cases.push(area);
        for (case, rects) in cases.iter().enumerate() {
            for kind in [Kind::Node, Kind::Way] {
                let many = ranges_for(kind, rects);
                let each = one_by_one(kind, rects);
                assert!(covers(&each, &many), "case {case}");
                let mut cells = sample_cells(&each);
                for _ in 0..2000 {
                    let r = &rects[rnd(rects.len() as u64) as usize];
                    if r.is_empty() {
                        continue;
                    }
                    let level = if kind == Kind::Node { MAX_LEVEL } else { rnd(17) as u8 };
                    let mut near = |a: u32, b: u32| (a as u64).saturating_sub(1 << 21) + rnd((b - a) as u64 + (2 << 21));
                    let p = Pt { y: near(r.y0, r.y1).min(u32::MAX as u64) as u32, x: near(r.x0, r.x1).min(u32::MAX as u64) as u32 };
                    cells.push(crate::geo::cell_at(level, p));
                }
                for c in cells {
                    assert_eq!(cell_in_ranges(c, &many), cell_meets(kind, c, rects), "case {case} {kind:?} {c:?}");
                }
            }
        }
    }

    /// Whether every range of `small` lies within a range of `big`.
    fn covers(big: &[CodeRange], small: &[CodeRange]) -> bool {
        small.iter().all(|s| big.iter().any(|b| b.level == s.level && b.lo <= s.lo && s.hi <= b.hi))
    }

    /// The cell of a way is in the `arc_ranges` of a rectangle that its
    /// great-circle edge meets north or south of its box (a thin band at
    /// the extreme latitude of the edge, over its longitudes), which
    /// `ranges_for` misses for some. `arc_ranges` hold `ranges_for`, and
    /// with many rectangles the ranges of each one.
    #[test]
    fn arc_ranges_hold_ways_whose_edges_meet() {
        let mut seed = 0x5851_f42d_4c95_7f2du64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) as f64 / (1u64 << 53) as f64
        };
        let mut missed = 0;
        let mut bands = Vec::new();
        for _ in 0..4000 {
            // widths from 10^-3 to 170 degrees
            let d = 10f64.powf(next() * 5.3 - 3.0).min(170.0);
            let la = next() * 160.0 - 80.0;
            let lb = la + (next() - 0.5) * d * 0.01;
            let lo = next() * (360.0 - d) - 180.0;
            let (a, b) = (Pt::from_ll(la, lo), Pt::from_ll(lb, lo + d));
            let mut bx = Rect::point(a);
            bx.extend(b);
            let cell = crate::geo::anchor_cell(&bx);
            let (s, n) = crate::geo::Segment::new(a.lat(), a.lon(), b.lat(), b.lon()).lat_extent();
            let y = ((if la >= 0.0 { n } else { s } + 91.0) * 1e7) as u32;
            let band = Rect { y0: y - 1, x0: bx.x0, y1: y + 1, x1: bx.x1 };
            let arc = arc_ranges(Kind::Way, &[band]);
            let plain = ranges_for(Kind::Way, &[band]);
            assert!(cell_in_ranges(cell, &arc), "{la} {lb} {lo} {d}");
            assert!(bx.arc_box().intersects(&band), "{la} {lb} {lo} {d}");
            assert!(covers(&arc, &plain), "{la} {lb} {lo} {d}");
            missed += !cell_in_ranges(cell, &plain) as usize;
            bands.push(band);
        }
        assert!(missed > 0);
        // many small rectangles go through `tile_runs`
        let small: Vec<Rect> = bands.iter().take(200).map(|b| Rect { x1: b.x0.saturating_add(50_000), ..*b }).collect();
        let each: Vec<CodeRange> = small.iter().flat_map(|r| arc_ranges(Kind::Way, std::slice::from_ref(r))).collect();
        assert!(covers(&arc_ranges(Kind::Way, &small), &each));
        assert_eq!(arc_ranges(Kind::Node, &small), ranges_for(Kind::Node, &small));
    }

    /// The ranges hold every cell that may hold an element meeting one of
    /// the rectangles (`cell_meets`), computed cell by cell: random sets of
    /// 1 to 300 rectangles (alone through `level_ranges`, more than 32
    /// through `tile_runs`, `join_rows` and `level_ranges_many`), from points
    /// to the whole key space, many at its ends in longitude (the
    /// antimeridian, boxes across it as two rectangles) and bands of the
    /// whole width. Every cell of the levels up to 7; above, the cells around
    /// the corners of 40 rectangles and random ones inside and anywhere.
    /// Each `level_ranges` and `level_ranges_many` holds the cells of its
    /// rectangles as well.
    #[test]
    fn ranges_hold_every_cell_of_the_rectangles() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut rnd = move |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) % n.max(1)
        };
        let cell = |level: u8, cy: u32, cx: u32| -> Cell {
            if level == 0 {
                return Cell { level: 0, code: 0 };
            }
            let s = 16 - level as u32;
            Cell { level, code: crate::geo::morton(cy << s, cx << s) }
        };
        for case in 0..48u64 {
            let n = [1, 3, 20, 33, 60, 300][(case % 6) as usize];
            let mut rects: Vec<Rect> = Vec::new();
            while rects.len() < n {
                let size = |rnd: &mut dyn FnMut(u64) -> u64| -> u64 { (1u64 << rnd(33)) - 1 + rnd(2) };
                let (h, w) = (size(&mut rnd), size(&mut rnd));
                let y0 = rnd(u32::MAX as u64 + 1);
                let y1 = (y0 + h).min(u32::MAX as u64);
                let (x0, x1) = match rnd(6) {
                    // at the west or east end
                    0 => (0, w.min(u32::MAX as u64)),
                    1 => ((u32::MAX as u64).saturating_sub(w), u32::MAX as u64),
                    // the whole width
                    2 => (0, u32::MAX as u64),
                    _ => {
                        let x0 = rnd(u32::MAX as u64 + 1);
                        (x0, (x0 + w).min(u32::MAX as u64))
                    }
                };
                let r = Rect { y0: y0 as u32, x0: x0 as u32, y1: y1 as u32, x1: x1 as u32 };
                if rnd(4) == 0 {
                    // a box across the antimeridian
                    let (s, wl, d) = (rnd(170) as f64 - 85.0, 180.0 - rnd(30_000) as f64 / 1000.0, rnd(5_000) as f64 / 1000.0);
                    rects.extend(crate::geo::BBox { south: s, west: wl, north: s + d, east: -180.0 + d }.rects());
                } else {
                    rects.push(r);
                }
            }
            if case % 5 == 0 {
                rects.push(Rect::EMPTY);
            }
            for kind in [Kind::Node, Kind::Way] {
                let ranges = ranges_for(kind, &rects);
                let levels: Vec<u8> = if kind == Kind::Node { vec![MAX_LEVEL] } else { (0..=MAX_LEVEL).collect() };
                for &level in &levels {
                    let loose = kind != Kind::Node;
                    let many = level_ranges_many(level, &rects, loose);
                    let each: Vec<Vec<CodeRange>> = rects.iter().map(|r| level_ranges(level, r, loose)).collect();
                    let check = |c: Cell| {
                        if !cell_meets(kind, c, &rects) {
                            return;
                        }
                        let ok = cell_in_ranges(c, &ranges) && cell_in_ranges(c, &many);
                        assert!(ok, "case {case} {kind:?} {c:?} ranges_for {} many {}", cell_in_ranges(c, &ranges), cell_in_ranges(c, &many));
                        for (r, e) in rects.iter().zip(&each) {
                            if cell_meets(kind, c, std::slice::from_ref(r)) {
                                assert!(cell_in_ranges(c, e), "case {case} {kind:?} {c:?} {r:?}");
                            }
                        }
                    };
                    if level <= 7 {
                        for cy in 0..1u32 << level {
                            for cx in 0..1u32 << level {
                                check(cell(level, cy, cx));
                            }
                        }
                        continue;
                    }
                    let shift = 32 - level as u32;
                    let top = (1u64 << level) - 1;
                    let mut cells = Vec::new();
                    for r in rects.iter().filter(|r| !r.is_empty()).take(40) {
                        for (y, x) in [(r.y0, r.x0), (r.y0, r.x1), (r.y1, r.x0), (r.y1, r.x1)] {
                            for dy in -2i64..=2 {
                                for dx in -2i64..=2 {
                                    let cy = ((y >> shift) as i64 + dy).clamp(0, top as i64) as u32;
                                    let cx = ((x >> shift) as i64 + dx).clamp(0, top as i64) as u32;
                                    cells.push((cy, cx));
                                }
                            }
                        }
                        for _ in 0..8 {
                            let cy = (r.y0 >> shift) as u64 + rnd(((r.y1 >> shift) - (r.y0 >> shift)) as u64 + 1);
                            let cx = (r.x0 >> shift) as u64 + rnd(((r.x1 >> shift) - (r.x0 >> shift)) as u64 + 1);
                            cells.push((cy as u32, cx as u32));
                        }
                    }
                    for _ in 0..200 {
                        cells.push((rnd(top + 1) as u32, rnd(top + 1) as u32));
                    }
                    for (cy, cx) in cells {
                        check(cell(level, cy, cx));
                    }
                }
            }
        }
    }
}
