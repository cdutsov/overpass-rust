//! LMDB-backed element store.
//!
//! Tables per element kind (`n`, `w`, `r`, `a`):
//! - `{k}_data`: element chunks. The key `cell(5) ++ id(8)` is the lower
//!   bound of the chunk: it holds the elements whose (cell, id) lies between
//!   its key and the next key, sorted, possibly from many cells.
//! - `{k}_meta`: meta data chunks, keyed the same way with their own bounds.
//! - `{k}_ids`: `id >> 9` (8 bytes BE) -> delta-coded (id low bits, cell).
//! - `{k}_tags`: `key 0 value 0 cell(5)` -> (cell, ids) groups of that tag
//!   from the key's cell up to the next entry's cell.
//!
//! Shared tables: `relmembers` (`mtype(1) member_id >> 8 (8)` -> (member
//! id low byte, relation id) pairs), `pending` (`node_id(8) way_id(8)` ->
//! empty: ways waiting for a node that does not exist yet), `users` (uid BE
//! -> name), `info` (name -> value) and `area_blocks`.
//!
//! Attic tables hold past states of nodes, ways and relations. The tables exist
//! in all databases and are filled when
//! `info` has `attic = 1`:
//! - `{k}_adata`: chunks of attic records, keyed like `{k}_data`.
//! - `{k}_aids`: `id >> 9` -> (id low bits, cell, latest `expires` in that cell).
//! - `{k}_atags`: as `{k}_tags`, over all attic states.
//! - `{k}_changes`: stamp (8 bytes BE) -> ids changed at that time.
//! - `arelmembers`: as `relmembers`, over all attic states.
//!
//! LMDB gives readers consistent snapshots while a single writer applies
//! updates, which replaces the C++ dispatcher.

pub mod codec;

use crate::geo::{Cell, CodeRange, cell_in_ranges};
use crate::model::*;
use anyhow::{Context, Result, bail};
use codec::{MetaRec, Pick};
use heed::types::Bytes;
use heed::{Database, Env, EnvOpenOptions, RoTxn, RwTxn};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Bound;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{Mutex, OnceLock};

/// Version of the storage format, kept in `info` under `format`. Pull request #11 uses 5 and 6.
const FORMAT: &str = "7";

/// The same format with attic data, which `enable_attic` turns on.
const FORMAT_ATTIC: &str = "8";

/// Reader slots of the lock file. Whichever process opens the database first
/// sets them, so writers ask for as many as a server may need.
const READERS: u32 = 1022;

/// Default of `--index-threads`.
pub const INDEX_THREADS: usize = 16;

/// `info` key present while a bulk import runs.
pub const IMPORT_RUNNING: &str = "import_running";
/// Info key counting the commits: two read transactions with the same
/// count see the same data (`Snapshot::sibling`).
const COMMITS: &str = "commits";
const UPDATE_LOCK: &str = "update.lock";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Kind {
    Node = 0,
    Way = 1,
    Relation = 2,
    Area = 3,
}

impl Kind {
    pub const ALL: [Kind; 4] = [Kind::Node, Kind::Way, Kind::Relation, Kind::Area];
    fn prefix(self) -> &'static str {
        match self {
            Kind::Node => "n",
            Kind::Way => "w",
            Kind::Relation => "r",
            Kind::Area => "a",
        }
    }
    pub fn elem_type(self) -> ElemType {
        match self {
            Kind::Node => ElemType::Node,
            Kind::Way => ElemType::Way,
            Kind::Relation => ElemType::Relation,
            Kind::Area => ElemType::Area,
        }
    }
}

/// A chunk table: element data or meta data of a kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Table {
    Data(Kind),
    Meta(Kind),
    Attic(Kind),
}

/// Which tag index or relation member index to read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Index {
    Current,
    Attic,
}

struct KindDbs {
    data: Database<Bytes, Bytes>,
    meta: Database<Bytes, Bytes>,
    ids: Database<Bytes, Bytes>,
    tags: Database<Bytes, Bytes>,
    /// Not in databases from before attic support, nor for areas.
    attic: Option<AtticDbs>,
}

#[derive(Clone, Copy)]
struct AtticDbs {
    data: Database<Bytes, Bytes>,
    ids: Database<Bytes, Bytes>,
    tags: Database<Bytes, Bytes>,
    changes: Database<Bytes, Bytes>,
}

pub struct Db {
    env: Env,
    kinds: Vec<KindDbs>,
    relmembers: Database<Bytes, Bytes>,
    /// Not in databases from before attic support.
    arelmembers: Option<Database<Bytes, Bytes>>,
    pending: Database<Bytes, Bytes>,
    users: Database<Bytes, Bytes>,
    info: Database<Bytes, Bytes>,
    /// `block_tile(4) area_id(4)` -> polylines of that area in that tile
    area_blocks: Database<Bytes, Bytes>,
    /// Threads that read an index from disk beside the thread of the query,
    /// shared by all queries. Started when first needed.
    index_pool: OnceLock<rayon::ThreadPool>,
    index_threads: usize,
    /// Those without work.
    free_index_threads: AtomicUsize,
}

pub type ChunkKey = [u8; 13];

/// Sink of `Db::dump_lines` with the calls the dump makes.
struct Lines<'a>(&'a mut dyn FnMut(String));

impl Lines<'_> {
    fn states<T: codec::AtticBody + std::fmt::Debug>(&mut self, p: &str, v: &[u8]) -> Result<()> {
        for r in codec::decode_attic::<T>(v, Pick::All)? {
            for state in r.states {
                self.push(format!("{p} attic {} {:?} {state:?}", r.id, r.cell));
            }
        }
        Ok(())
    }

    fn push(&mut self, l: String) {
        (self.0)(l)
    }

    fn extend(&mut self, it: impl IntoIterator<Item = String>) {
        for l in it {
            (self.0)(l)
        }
    }
}

pub fn chunk_key(cell: Cell, id: Id) -> ChunkKey {
    let mut k = [0u8; 13];
    k[..5].copy_from_slice(&cell.to_bytes());
    k[5..].copy_from_slice(&id.to_be_bytes());
    k
}

fn to_chunk_key(k: &[u8]) -> Result<ChunkKey> {
    k.try_into().context("bad chunk key")
}

const MAX_INDEX_PART: usize = 200;

/// Encode a tag key or value for the tag index. Long strings, and strings
/// with NUL bytes (the field separator), become a prefix, the marker byte 1
/// and a hash in hex; such entries never contain NUL, and matches against
/// them are verified on the element.
pub fn index_part(s: &str, out: &mut Vec<u8>) {
    if s.len() <= MAX_INDEX_PART && !s.as_bytes().contains(&0) {
        out.extend_from_slice(s.as_bytes());
        return;
    }
    let mut cut = s.len().min(MAX_INDEX_PART - 9);
    while !s.is_char_boundary(cut) {
        cut -= 1;
    }
    out.extend(
        s.as_bytes()[..cut]
            .iter()
            .map(|&b| if b == 0 { 1 } else { b }),
    );
    out.push(1);
    let mut h: u32 = 0x811c_9dc5;
    for b in s.bytes() {
        h = (h ^ b as u32).wrapping_mul(0x0100_0193);
    }
    out.extend_from_slice(format!("{h:08x}").as_bytes());
}

/// Tag index key prefix of one (key, value): `key 0 value 0`.
pub fn tag_prefix(k: &str, v: &str) -> Vec<u8> {
    let mut p = Vec::with_capacity(k.len() + v.len() + 7);
    index_part(k, &mut p);
    p.push(0);
    index_part(v, &mut p);
    p.push(0);
    p
}

fn memchr0(b: &[u8]) -> Option<usize> {
    b.iter().position(|&c| c == 0)
}

/// Gives threads back to `Db::free_index_threads`.
struct Release<'e>(&'e AtomicUsize, usize);

impl Drop for Release<'_> {
    fn drop(&mut self) {
        self.0.fetch_add(self.1, SeqCst);
    }
}

/// The values a thread of `scan_tags_par` walks: from `at` (the value it
/// is in) up to `hi` (exclusive).
#[derive(Default)]
struct Part {
    at: Vec<u8>,
    hi: Vec<u8>,
}

struct TagParts {
    todo: Mutex<Vec<(Vec<u8>, Vec<u8>)>>,
    running: Vec<Mutex<Part>>,
    // Threads holding a part (in `running` or about to put it there).
    busy: AtomicUsize,
}

impl TagParts {
    // Next part for thread `i`: a prefix not started, else the upper half
    // of the widest part another thread is in. None when every part is
    // done; a thread waits while others still work, as their parts may
    // be split.
    fn take(&self, i: usize, halt: &impl Fn() -> bool) -> Option<(Vec<u8>, Vec<u8>)> {
        let mut wait = 50;
        loop {
            {
                let mut t = self.todo.lock().unwrap();
                if let Some(p) = t.pop() {
                    self.busy.fetch_add(1, SeqCst);
                    return Some(p);
                }
            }
            let widest = (0..self.running.len())
                .filter(|&j| j != i)
                .filter_map(|j| {
                    let g = self.running[j].lock().unwrap();
                    Some((split_width(&g.at, &g.hi)?, j))
                })
                .max_by(|a, b| a.0.total_cmp(&b.0));
            if let Some((_, j)) = widest {
                let mut g = self.running[j].lock().unwrap();
                if let Some(mid) = midpoint(&g.at, &g.hi) {
                    let hi = std::mem::replace(&mut g.hi, mid.clone());
                    self.busy.fetch_add(1, SeqCst);
                    return Some((mid, hi));
                }
                continue;
            }
            if self.busy.load(SeqCst) == 0 || halt() {
                return None;
            }
            // With ranges a walker cannot be split while it reads a
            // value with many entries (highway=residential).
            std::thread::sleep(std::time::Duration::from_micros(wait));
            wait = (wait * 2).min(5000);
        }
    }
}

// Gives a part back when its walk ends, also by an error or a
// panic, so that no thread waits for it to be split.
struct ActivePart<'a>(&'a Mutex<Part>, &'a AtomicUsize);
impl Drop for ActivePart<'_> {
    fn drop(&mut self) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Part::default();
        self.1.fetch_sub(1, SeqCst);
    }
}

// Read at most this many entries of a value before seeking past it
// (rejected) or switching to the range scan (accepted with ranges).
const VALUE_STEPS: usize = 16;

struct ValueScan<'a> {
    vstart: usize,
    within: &'a [u8],
    lo: &'a [u8],
    part: Option<&'a std::sync::Mutex<Part>>,
    ranges: Option<&'a [CodeRange]>,
}

#[derive(Default)]
struct TagValue<'t> {
    prefix: &'t [u8],
    wanted: bool,
    seen: usize,
    visited: Option<&'t [u8]>,
}

enum ValueStep {
    Read,
    Ignore,
    End(Scan),
}

impl TagValue<'_> {
    fn step(&mut self, ranged: bool) -> ValueStep {
        self.seen += 1;
        if self.seen > VALUE_STEPS && (ranged || !self.wanted) {
            ValueStep::End(Scan::SkipValue)
        } else if self.wanted {
            ValueStep::Read
        } else {
            ValueStep::Ignore
        }
    }
}

impl ValueScan<'_> {
    // Read consecutive entries. SkipValue asks the caller to seek past
    // this value, reading its remaining ranges first if still wanted.
    fn visit<'t>(
        &self,
        entries: heed::RoRange<'t, Bytes, Bytes>,
        value: &mut TagValue<'t>,
        accept: &mut impl FnMut(&[u8]) -> Scan,
        f: &mut impl FnMut(&[u8], Cell, &[Id]) -> Result<Scan>,
    ) -> Result<Scan> {
        let mut ahead = ReadAhead::default();
        for item in entries {
            let (k, v) = item?;
            ahead.at(k);
            match self.entry(k, value, accept) {
                ValueStep::Ignore => continue,
                ValueStep::End(result) => return Ok(result),
                ValueStep::Read => {}
            }
            value.visited = Some(k);
            match visit_entry(value.prefix, self.vstart, k, v, self.ranges, f)? {
                Scan::Stop => return Ok(Scan::Stop),
                Scan::SkipValue => value.wanted = false,
                Scan::Next => {}
            }
        }
        Ok(Scan::Next)
    }

    fn entry<'t>(
        &self,
        k: &'t [u8],
        value: &mut TagValue<'t>,
        accept: &mut impl FnMut(&[u8]) -> Scan,
    ) -> ValueStep {
        if !k.starts_with(self.within) {
            return ValueStep::End(Scan::Next);
        }
        // Entry keys are key 0 value 0 cell(5).
        if k.len() < self.vstart + 6 || k[k.len() - 6] != 0 {
            return ValueStep::Ignore;
        }
        if self.ranges.is_none() && !self.in_part(k) {
            return ValueStep::End(Scan::Next);
        }
        let p = &k[..k.len() - 5];
        if p != value.prefix {
            return self.begin(p, value, accept);
        }
        value.step(self.ranges.is_some())
    }

    fn begin<'t>(
        &self,
        p: &'t [u8],
        value: &mut TagValue<'t>,
        accept: &mut impl FnMut(&[u8]) -> Scan,
    ) -> ValueStep {
        let text = &p[self.vstart..p.len() - 1];
        if memchr0(text).is_some() {
            return ValueStep::Ignore;
        }
        *value = TagValue {
            prefix: p,
            ..Default::default()
        };
        if self.ranges.is_some() && self.part.is_some() {
            // A value starting before lo belongs to the preceding part.
            if p < self.lo {
                return ValueStep::End(Scan::SkipValue);
            }
            if !self.in_part(p) {
                return ValueStep::End(Scan::Next);
            }
        }
        value.wanted = match accept(text) {
            Scan::Next => true,
            Scan::SkipValue => false,
            Scan::Stop => return ValueStep::End(Scan::Stop),
        };
        value.step(self.ranges.is_some())
    }

    // With ranges, parts split between values. Otherwise they can split
    // between entries of one value. A worker can lower hi during the scan.
    fn in_part(&self, key: &[u8]) -> bool {
        let Some(part) = self.part else { return true };
        let mut g = part.lock().unwrap();
        if key >= g.hi.as_slice() {
            return false;
        }
        g.at.clear();
        g.at.extend_from_slice(key);
        true
    }
}

/// The smallest byte string after every string starting with `p` (which
/// is not all 0xFF: a key prefix holds the 0 after the key).
fn successor(p: &[u8]) -> Vec<u8> {
    let mut s = p.to_vec();
    while s.last() == Some(&0xFF) {
        s.pop();
    }
    if let Some(b) = s.last_mut() {
        *b += 1;
    }
    s
}

/// The first 8 bytes of `s` from `n` on as a number (zeros after the end).
fn word_at(s: &[u8], n: usize) -> u64 {
    let mut w = [0u8; 8];
    for (i, b) in s.iter().skip(n).take(8).enumerate() {
        w[i] = *b;
    }
    u64::from_be_bytes(w)
}

/// A byte string about halfway between `a` and `b` in byte order, strictly
/// between them; None when `a` is not below `b` or they are too close.
fn midpoint(a: &[u8], b: &[u8]) -> Option<Vec<u8>> {
    if a >= b {
        return None;
    }
    let n = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let (x, y) = (word_at(a, n), word_at(b, n));
    if y <= x + 1 {
        return None;
    }
    let mut m = a[..n].to_vec();
    m.extend_from_slice(&(x + (y - x) / 2).to_be_bytes());
    Some(m)
}

/// Rough size of the byte order interval from `a` to `b` (to pick the
/// part to split), None when it cannot be split.
fn split_width(a: &[u8], b: &[u8]) -> Option<f64> {
    midpoint(a, b)?;
    let n = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    Some((word_at(b, n) - word_at(a, n)) as f64 * 256f64.powi(-(n as i32)))
}

/// What a tag index scan does after an entry, or with a value it is
/// about to read.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Scan {
    Next,
    /// Skip the remaining cells of this value.
    SkipValue,
    Stop,
}

/// Pass the (cell, ids) groups of the tag index entry `k` -> `v` of the
/// value with prefix `p` (`key 0 value 0`, the value from `vstart`) to `f`,
/// cells in `ranges` only.
fn visit_entry(
    p: &[u8],
    vstart: usize,
    k: &[u8],
    v: &[u8],
    ranges: Option<&[CodeRange]>,
    f: &mut impl FnMut(&[u8], Cell, &[Id]) -> Result<Scan>,
) -> Result<Scan> {
    let val = &p[vstart..p.len() - 1];
    let base = Cell::from_bytes(&k[p.len()..]);
    let mut end = Scan::Next;
    codec::visit_tag_entry(
        base,
        v,
        |cell| ranges.is_none_or(|r| cell_in_ranges(cell, r)),
        |cell, ids| {
            end = f(val, cell, ids)?;
            Ok(end == Scan::Next)
        },
    )?;
    Ok(end)
}

/// Address space reserved for the memory map (sparse; the file grows as needed).
fn map_size() -> usize {
    std::env::var("OVERPASS_MAP_SIZE")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1 << 40)
}

impl Db {
    /// Open a database for writing, creating it if needed (import, update,
    /// replicate).
    pub fn open(path: &Path) -> Result<Db> {
        std::fs::create_dir_all(path).with_context(|| format!("creating {}", path.display()))?;
        // SAFETY: the file is changed through LMDB only, which locks against
        // other writers; `compact` replaces it only when nobody else has it open.
        let env = unsafe {
            EnvOpenOptions::new()
                .map_size(map_size())
                .max_dbs(48)
                .max_readers(READERS)
                .open(path)
                .with_context(|| format!("opening database at {}", path.display()))?
        };
        let mut wtxn = env.write_txn()?;
        let mut kinds = Vec::new();
        for kind in Kind::ALL {
            let p = kind.prefix();
            let attic = if kind == Kind::Area {
                None
            } else {
                Some(AtticDbs {
                    data: env.create_database(&mut wtxn, Some(&format!("{p}_adata")))?,
                    ids: env.create_database(&mut wtxn, Some(&format!("{p}_aids")))?,
                    tags: env.create_database(&mut wtxn, Some(&format!("{p}_atags")))?,
                    changes: env.create_database(&mut wtxn, Some(&format!("{p}_changes")))?,
                })
            };
            kinds.push(KindDbs {
                data: env.create_database(&mut wtxn, Some(&format!("{p}_data")))?,
                meta: env.create_database(&mut wtxn, Some(&format!("{p}_meta")))?,
                ids: env.create_database(&mut wtxn, Some(&format!("{p}_ids")))?,
                tags: env.create_database(&mut wtxn, Some(&format!("{p}_tags")))?,
                attic,
            });
        }
        let relmembers = env.create_database(&mut wtxn, Some("relmembers"))?;
        let arelmembers = Some(env.create_database(&mut wtxn, Some("arelmembers"))?);
        let pending = env.create_database(&mut wtxn, Some("pending"))?;
        let users = env.create_database(&mut wtxn, Some("users"))?;
        let info: Database<Bytes, Bytes> = env.create_database(&mut wtxn, Some("info"))?;
        let area_blocks = env.create_database(&mut wtxn, Some("area_blocks"))?;
        let format = info.get(&wtxn, "format".as_bytes())?.map(|f| f.to_vec());
        match format {
            Some(f) => check_format(path, Some(&f))?,
            None if kinds.iter().any(|k| k.ids.len(&wtxn).is_ok_and(|n| n > 0)) => {
                check_format(path, None)?
            }
            None => info.put(&mut wtxn, "format".as_bytes(), FORMAT.as_bytes())?,
        }
        wtxn.commit()?;
        Ok(Db {
            arelmembers,
            env,
            kinds,
            relmembers,
            pending,
            users,
            info,
            area_blocks,
            index_pool: OnceLock::new(),
            index_threads: INDEX_THREADS,
            free_index_threads: AtomicUsize::new(INDEX_THREADS),
        })
    }

    /// Open an existing database for queries, without taking the writer
    /// lock. `readers`: concurrent snapshots to allow. `index_threads`: see
    /// `index_pool`.
    pub fn open_read(path: &Path, readers: u32, index_threads: usize) -> Result<Db> {
        if !path.join("data.mdb").exists() {
            anyhow::bail!(
                "no database at {}; create one with `overpass import`",
                path.display()
            );
        }
        // SAFETY: as in `open`; the only flag set does not turn off locking.
        let env = unsafe {
            let mut o = EnvOpenOptions::new();
            o.map_size(map_size())
                .max_dbs(48)
                .max_readers(readers.max(READERS));
            // Random access: read-ahead only pollutes the page cache.
            o.flags(heed::EnvFlags::NO_READ_AHEAD);
            o.open(path)
                .with_context(|| format!("opening database at {}", path.display()))?
        };
        // Reader slots of crashed processes would otherwise stay taken.
        env.clear_stale_readers()?;
        let rtxn = env.read_txn()?;
        let open = |name: &str| -> Result<Database<Bytes, Bytes>> {
            env.open_database::<Bytes, Bytes>(&rtxn, Some(name))?
                .with_context(|| {
                    format!(
                        "database at {} does not have the table {name}",
                        path.display()
                    )
                })
        };
        let info = open("info")?;
        check_format(path, info.get(&rtxn, "format".as_bytes())?)?;
        if info.get(&rtxn, IMPORT_RUNNING.as_bytes())?.is_some() {
            if updates_locked(path) {
                bail!(
                    "an import into {} is running; try again when it has finished",
                    path.display()
                );
            }
            bail!(
                "the import into {} did not finish; delete the database and import again",
                path.display()
            );
        }
        let mut kinds = Vec::new();
        for kind in Kind::ALL {
            let p = kind.prefix();
            let optional = |name: String| env.open_database::<Bytes, Bytes>(&rtxn, Some(&name));
            let attic = match (
                optional(format!("{p}_adata"))?,
                optional(format!("{p}_aids"))?,
                optional(format!("{p}_atags"))?,
                optional(format!("{p}_changes"))?,
            ) {
                (Some(data), Some(ids), Some(tags), Some(changes)) => Some(AtticDbs {
                    data,
                    ids,
                    tags,
                    changes,
                }),
                _ => None,
            };
            kinds.push(KindDbs {
                data: open(&format!("{p}_data"))?,
                meta: open(&format!("{p}_meta"))?,
                ids: open(&format!("{p}_ids"))?,
                tags: open(&format!("{p}_tags"))?,
                attic,
            });
        }
        let (relmembers, pending, users, area_blocks) = (
            open("relmembers")?,
            open("pending")?,
            open("users")?,
            open("area_blocks")?,
        );
        let arelmembers = env.open_database::<Bytes, Bytes>(&rtxn, Some("arelmembers"))?;
        rtxn.commit()?;
        // Each index thread takes a reader slot. A lock file from before
        // `READERS` has only 126.
        let slots = env.info().maximum_number_of_readers.saturating_sub(readers);
        let index_threads = index_threads.min(slots as usize);
        Ok(Db {
            arelmembers,
            env,
            kinds,
            relmembers,
            pending,
            users,
            info,
            area_blocks,
            index_pool: OnceLock::new(),
            index_threads,
            free_index_threads: AtomicUsize::new(index_threads),
        })
    }

    /// None when the system refuses the threads.
    fn index_pool(&self) -> Option<&rayon::ThreadPool> {
        if self.index_pool.get().is_none() {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(self.index_threads)
                .thread_name(|_| "index-read".into())
                .build();
            let _ = self.index_pool.set(pool.ok()?);
        }
        self.index_pool.get()
    }

    fn k(&self, kind: Kind) -> &KindDbs {
        &self.kinds[kind as usize]
    }

    fn a(&self, kind: Kind) -> Result<AtticDbs> {
        self.k(kind)
            .attic
            .context("this database does not have attic tables")
    }

    fn chunks(&self, t: Table) -> Database<Bytes, Bytes> {
        match t {
            Table::Data(k) => self.k(k).data,
            Table::Meta(k) => self.k(k).meta,
            Table::Attic(k) => self.k(k).attic.expect("attic table").data,
        }
    }

    /// The tag index of a kind.
    fn tag_db(&self, kind: Kind, index: Index) -> Result<Database<Bytes, Bytes>> {
        Ok(match index {
            Index::Current => self.k(kind).tags,
            Index::Attic => self.a(kind)?.tags,
        })
    }

    fn member_db(&self, index: Index) -> Result<Database<Bytes, Bytes>> {
        match index {
            Index::Current => Ok(self.relmembers),
            Index::Attic => self
                .arelmembers
                .context("this database does not have attic tables"),
        }
    }

    /// Bytes (pages times page size) and entries of every table.
    pub fn table_sizes(&self) -> Result<Vec<(String, u64, usize)>> {
        let txn = self.env.read_txn()?;
        let mut tables: Vec<(String, Database<Bytes, Bytes>)> = Vec::new();
        for kind in Kind::ALL {
            let p = kind.prefix();
            let kd = self.k(kind);
            tables.extend([
                (format!("{p}_data"), kd.data),
                (format!("{p}_meta"), kd.meta),
                (format!("{p}_ids"), kd.ids),
                (format!("{p}_tags"), kd.tags),
            ]);
            if let Some(a) = kd.attic {
                tables.extend([
                    (format!("{p}_adata"), a.data),
                    (format!("{p}_aids"), a.ids),
                    (format!("{p}_atags"), a.tags),
                    (format!("{p}_changes"), a.changes),
                ]);
            }
        }
        tables.push(("relmembers".into(), self.relmembers));
        if let Some(a) = self.arelmembers {
            tables.push(("arelmembers".into(), a));
        }
        tables.extend([
            ("pending".into(), self.pending),
            ("users".into(), self.users),
            ("area_blocks".into(), self.area_blocks),
        ]);
        let mut out = Vec::new();
        for (name, db) in tables {
            let st = db.stat(&txn)?;
            let pages = st.branch_pages + st.leaf_pages + st.overflow_pages;
            out.push((name, pages as u64 * st.page_size as u64, st.entries));
        }
        Ok(out)
    }

    /// Every record and index entry, decoded, one line each, sorted: two
    /// databases with the same content give the same text whatever their
    /// chunk boundaries (a check for import paths and loaders). The dump
    /// includes areas and the entries of `info`.
    pub fn dump_logical(&self, out: &mut dyn std::io::Write) -> Result<()> {
        let mut lines = Vec::new();
        self.dump_lines(&mut |l| lines.push(l))?;
        lines.sort_unstable();
        for l in lines {
            writeln!(out, "{l}")?;
        }
        Ok(())
    }

    /// The lines of `dump_logical`, unsorted, to `emit`.
    pub fn dump_lines(&self, emit: &mut dyn FnMut(String)) -> Result<()> {
        let snap = self.snapshot()?;
        let mut lines = Lines(emit);
        for kind in Kind::ALL {
            snap.dump_kind(kind, &mut lines)?;
        }
        snap.dump_shared(&mut lines)
    }

    pub fn snapshot(&self) -> Result<Snapshot<'_>> {
        Ok(Snapshot {
            db: self,
            txn: self.env.read_txn()?,
        })
    }

    pub fn write(&self) -> Result<WriteTxn<'_>> {
        Ok(WriteTxn {
            db: self,
            txn: self.env.write_txn()?,
            tag_delta: BTreeMap::new(),
            id_delta: BTreeMap::new(),
            member_delta: BTreeMap::new(),
            attic_id_delta: BTreeMap::new(),
            change_delta: BTreeMap::new(),
        })
    }

    /// Directory of the database.
    pub fn path(&self) -> &Path {
        self.env.path()
    }

    /// Whether the database is empty (a bulk import can start).
    pub fn is_empty(&self) -> Result<bool> {
        let txn = self.env.read_txn()?;
        for k in &self.kinds {
            if !k.ids.is_empty(&txn)? {
                return Ok(false);
            }
            if let Some(a) = &k.attic {
                if !a.ids.is_empty(&txn)? || !a.changes.is_empty(&txn)? {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// Fail if a bulk import into this database did not finish. For holders
    /// of `lock_updates`: without it, the import can still be running.
    pub fn check_complete(&self, path: &Path) -> Result<()> {
        let txn = self.env.read_txn()?;
        if self.info.get(&txn, IMPORT_RUNNING.as_bytes())?.is_some() {
            bail!(
                "the import into {} did not finish; delete the database and import again",
                path.display()
            );
        }
        Ok(())
    }

    /// Bytes in use and file size.
    pub fn usage(&self) -> Result<(u64, u64)> {
        Ok((self.env.non_free_pages_size()?, self.env.real_disk_size()?))
    }

    /// Whether another process has the database open: each one holds a
    /// shared lock on the first byte of `lock.mdb`.
    pub fn used_by_others(&self) -> Result<bool> {
        use rustix::process::{Flock, FlockType, fcntl_getlk};
        let f = std::fs::File::open(self.path().join("lock.mdb"))?;
        let holder = fcntl_getlk(
            &f,
            &Flock {
                length: 1,
                ..Flock::from(FlockType::WriteLock)
            },
        );
        // Closing any descriptor of the file would drop this process's own lock.
        std::mem::forget(f);
        Ok(holder?.is_some())
    }

    /// Lock held by a command that changes the data, until the file is
    /// dropped. A full build of the areas reads the data for
    /// minutes and would replace areas that an update built meanwhile.
    pub fn lock_updates(path: &Path) -> Result<std::fs::File> {
        std::fs::create_dir_all(path).with_context(|| format!("creating {}", path.display()))?;
        let file = path.join(UPDATE_LOCK);
        let f = std::fs::File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&file)
            .with_context(|| format!("opening {}", file.display()))?;
        match f.try_lock() {
            Ok(()) => Ok(f),
            Err(std::fs::TryLockError::WouldBlock) => {
                bail!("another command changes {}", path.display())
            }
            Err(std::fs::TryLockError::Error(e)) => {
                Err(e).with_context(|| format!("locking {}", file.display()))
            }
        }
    }

    /// Rewrite the database file without free pages. Fails if another process
    /// has the database open: it would go on with the old file.
    pub fn compact(self, path: &Path) -> Result<()> {
        if self.used_by_others()? {
            bail!(
                "another process uses the database at {}: stop it before compacting",
                path.display()
            );
        }
        let tmp = path.join("data.mdb.compact");
        let _ = std::fs::remove_file(&tmp);
        let lock = self.env.write_txn()?;
        self.env
            .copy_to_file(&tmp, heed::CompactionOption::Enabled)
            .with_context(|| format!("writing {}", tmp.display()))?;
        std::fs::rename(&tmp, path.join("data.mdb"))?;
        // The lock file holds the transaction id of the old file: with it, a
        // process opening the new file would read its empty meta page, and
        // an update would write over the data.
        std::fs::remove_file(path.join("lock.mdb"))?;
        lock.abort();
        Ok(())
    }
}

/// Whether a command holds `Db::lock_updates`.
fn updates_locked(path: &Path) -> bool {
    std::fs::File::open(path.join(UPDATE_LOCK))
        .is_ok_and(|f| matches!(f.try_lock_shared(), Err(std::fs::TryLockError::WouldBlock)))
}

fn check_format(path: &Path, found: Option<&[u8]>) -> Result<()> {
    match found {
        Some(f) if f == FORMAT.as_bytes() || f == FORMAT_ATTIC.as_bytes() => Ok(()),
        Some(f) => bail!(
            "database at {} has storage format {}, this version needs {FORMAT}; import the data again or convert it with examples/migrate.rs",
            path.display(),
            String::from_utf8_lossy(f)
        ),
        None => bail!(
            "database at {} has an older storage format; import the data again",
            path.display()
        ),
    }
}

// ---------------------------------------------------------------------------
// Chunk lookups shared by snapshots and write transactions.

/// The entries of `db` that hold keys of the cell ranges (ascending), each
/// once, in key order. `key` writes the low or the high key (`true`) of a
/// range; the cell is 5 bytes at `cell_at` in every key. An entry holds
/// the keys from its own up to that of the next entry (a chunk its
/// elements, a tag index entry its cells): the entries of a range are the
/// last one at or before its low key, when `holder` accepts that key, and
/// those up to its high key. Entries at or before `after` are left out,
/// and none at or past `upper` is read. `visit` gets key and value, and
/// stops the walk with false (which is then returned).
///
/// Asks the kernel to read the next leaf pages of an index while a cursor
/// walks it. The database is mapped without read-ahead, so each leaf that is
/// not in the page cache is a read to wait for. An import writes the leaves
/// one after the other; where updates have moved them, nothing is requested.
#[derive(Default)]
struct ReadAhead {
    /// The page of the last entry.
    page: usize,
    /// The last page requested.
    end: usize,
    /// Pages to be ahead: twice as many each time, from none after a jump.
    window: usize,
}

impl ReadAhead {
    const PAGE: usize = 4096;
    /// Pages a cursor may step over (a lookup skips ids) without a jump.
    const STEP: usize = 4;
    const WINDOW_MAX: usize = 64;

    /// The cursor is at the entry with this key.
    #[inline]
    fn at(&mut self, key: &[u8]) {
        let page = key.as_ptr() as usize / Self::PAGE;
        if page != self.page {
            let pages = self.turn(page);
            if !pages.is_empty() {
                Self::request(pages);
            }
        }
    }

    /// The pages to request when the cursor gets to `page`.
    fn turn(&mut self, page: usize) -> std::ops::Range<usize> {
        let near = page > self.page && page - self.page <= Self::STEP;
        self.page = page;
        if !near {
            (self.end, self.window) = (page, 0);
        } else if page + self.window / 2 >= self.end {
            self.window = (2 * self.window).clamp(Self::STEP, Self::WINDOW_MAX);
            let from = self.end.max(page) + 1;
            self.end = page + self.window;
            return from..self.end + 1;
        }
        0..0
    }

    fn request(pages: std::ops::Range<usize>) {
        #[cfg(test)]
        tests::REQUESTED.set(tests::REQUESTED.get() + pages.len());
        // The hint only starts reads: a failure changes nothing but the speed.
        // SAFETY: WILLNEED does not change what the memory holds, and the
        // kernel answers with an error for addresses that are not mapped.
        let _ = unsafe {
            rustix::mm::madvise(
                (pages.start * Self::PAGE) as *mut std::ffi::c_void,
                pages.len() * Self::PAGE,
                rustix::mm::Advice::WillNeed,
            )
        };
    }
}

/// One cursor walks the entries along the ranges. A search per range
/// (two, in fact) cost a statement over a country area tens of thousands
/// of searches per tag value, also for a value with one entry, and a
/// region scan as many per element kind. `next` is the first entry after
/// `last` (the last one visited or stepped over) once the cursor is
/// placed: a range that ends before its cell costs one comparison, or less
/// where no two ranges overlap (`apart`).
/// Entries before the one that holds the low key of a range are stepped
/// over, up to STEPS of them per range; then a search places the cursor
/// anew (few ranges among many entries).
#[allow(clippy::too_many_arguments)]
fn walk_ranges<'t>(
    db: Database<Bytes, Bytes>,
    txn: &'t RoTxn,
    upper: Bound<&[u8]>,
    after: Option<&[u8]>,
    ranges: &[CodeRange],
    apart: bool,
    cell_at: usize,
    key: impl Fn(&CodeRange, bool, &mut Vec<u8>),
    holder: impl Fn(&[u8]) -> bool,
    mut visit: impl FnMut(&'t [u8], &'t [u8]) -> Result<bool>,
) -> Result<bool> {
    debug_assert!(
        !apart
            || ranges
                .windows(2)
                .all(|w| (w[0].level, w[0].hi) < (w[1].level, w[1].lo))
    );
    let mut cursor = RangeCursor {
        iter: None,
        next: None,
        last: after,
        ahead: ReadAhead::default(),
    };
    let (mut lo, mut hi) = (Vec::new(), Vec::new());
    let mut remaining = ranges;
    while let Some(r) = cursor.next_range(&mut remaining, cell_at, apart) {
        key(r, true, &mut hi);
        if cursor.last.is_some_and(|k| k >= hi.as_slice()) {
            continue;
        }
        key(r, false, &mut lo);
        match cursor.advance(&lo, &holder, &mut visit)? {
            Position::Stop => return Ok(false),
            Position::Seek => cursor.seek(db, txn, &lo, upper, &holder)?,
            Position::Ready => {}
        }
        if !cursor.visit_through(&hi, &mut visit)? {
            return Ok(false);
        }
    }
    Ok(true)
}

enum Position {
    Ready,
    Seek,
    Stop,
}

struct RangeCursor<'t, 'a> {
    iter: Option<heed::RoRange<'t, Bytes, Bytes>>,
    next: Option<(&'t [u8], &'t [u8])>,
    last: Option<&'a [u8]>,
    ahead: ReadAhead,
}

impl<'t: 'a, 'a> RangeCursor<'t, 'a> {
    // A placed cursor has already visited the ranges before the next cell.
    fn next_range<'r>(
        &self,
        ranges: &mut &'r [CodeRange],
        cell_at: usize,
        apart: bool,
    ) -> Option<&'r CodeRange> {
        if self.iter.is_some() {
            let (k, _) = self.next?;
            if let Some(cell) = k.get(cell_at..cell_at + 5) {
                let before = |r: &CodeRange| {
                    cell > &Cell {
                        level: r.level,
                        code: r.hi,
                    }
                    .to_bytes()[..]
                };
                if apart && ranges.first().is_some_and(before) {
                    *ranges = &ranges[ranges.partition_point(before)..];
                } else {
                    while ranges.first().is_some_and(before) {
                        *ranges = &ranges[1..];
                    }
                }
            }
        }
        let (r, rest) = ranges.split_first()?;
        *ranges = rest;
        Some(r)
    }

    fn step(&mut self) -> Result<()> {
        self.next = match self.iter.as_mut() {
            Some(it) => it.next().transpose()?,
            None => None,
        };
        if let Some((k, _)) = self.next {
            self.ahead.at(k);
        }
        Ok(())
    }

    // Step over an entry only if its successor also precedes or equals lo.
    fn advance(
        &mut self,
        lo: &[u8],
        holder: &impl Fn(&[u8]) -> bool,
        visit: &mut impl FnMut(&'t [u8], &'t [u8]) -> Result<bool>,
    ) -> Result<Position> {
        const STEPS: usize = 16;
        if self.iter.is_none() {
            return Ok(Position::Seek);
        }
        for _ in 0..STEPS {
            let Some((k, v)) = self.next.filter(|(k, _)| *k < lo) else {
                return Ok(Position::Ready);
            };
            self.step()?;
            self.last = Some(k);
            if self.next.is_some_and(|(n, _)| n <= lo) {
                continue;
            }
            if holder(k) && !visit(k, v)? {
                return Ok(Position::Stop);
            }
            return Ok(Position::Ready);
        }
        Ok(if self.next.is_some_and(|(k, _)| k < lo) {
            Position::Seek
        } else {
            Position::Ready
        })
    }

    fn seek(
        &mut self,
        db: Database<Bytes, Bytes>,
        txn: &'t RoTxn,
        lo: &[u8],
        upper: Bound<&[u8]>,
        holder: &impl Fn(&[u8]) -> bool,
    ) -> Result<()> {
        let start = match db.get_lower_than_or_equal_to(txn, lo)? {
            Some((k, _)) if holder(k) => k,
            _ => lo,
        };
        let lower = match self.last {
            Some(l) if l >= start => Bound::Excluded(l),
            _ => Bound::Included(start),
        };
        self.iter = Some(db.range(txn, &(lower, upper))?);
        self.step()
    }

    fn visit_through(
        &mut self,
        hi: &[u8],
        visit: &mut impl FnMut(&'t [u8], &'t [u8]) -> Result<bool>,
    ) -> Result<bool> {
        while let Some((k, v)) = self.next {
            if k > hi {
                break;
            }
            self.last = Some(k);
            self.step()?;
            if !visit(k, v)? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// Chunks that may hold elements in the ranges (sorted by level and start),
/// each once, in key order (`walk_ranges`).
fn chunks_in_ranges<'t>(
    db: Database<Bytes, Bytes>,
    txn: &'t RoTxn,
    ranges: &[CodeRange],
) -> Result<Vec<&'t [u8]>> {
    let mut out = Vec::new();
    let key = |r: &CodeRange, high: bool, k: &mut Vec<u8>| {
        k.clear();
        k.extend_from_slice(&if high {
            chunk_key(
                Cell {
                    level: r.level,
                    code: r.hi,
                },
                u64::MAX,
            )
        } else {
            chunk_key(
                Cell {
                    level: r.level,
                    code: r.lo,
                },
                0,
            )
        });
    };
    walk_ranges(
        db,
        txn,
        Bound::Unbounded,
        None,
        ranges,
        false,
        0,
        key,
        |_| true,
        |k, v| {
            to_chunk_key(k)?;
            out.push(v);
            Ok(true)
        },
    )?;
    Ok(out)
}

/// Chunks holding the given (cell, id) positions (sorted), with the ids
/// each holds (sorted). A chunk up to `STEPS` entries after the last one
/// is reached by stepping a cursor, which costs less than a search from
/// the root of the tree: the 1.4 x 10^6 ways tagged boundary=
/// administrative lie in a ninth of the 3 x 10^6 way chunks.
fn chunks_for_pairs<'t>(
    db: Database<Bytes, Bytes>,
    txn: &'t RoTxn,
    pairs: &[(Cell, Id)],
) -> Result<Vec<(ChunkKey, &'t [u8], Vec<Id>)>> {
    const STEPS: usize = 8;
    fn entry<'t>(
        it: &mut impl Iterator<Item = heed::Result<(&'t [u8], &'t [u8])>>,
    ) -> Result<Option<(ChunkKey, &'t [u8])>> {
        match it.next() {
            Some(e) => {
                let (k, v) = e?;
                Ok(Some((to_chunk_key(k)?, v)))
            }
            None => Ok(None),
        }
    }
    let mut out: Vec<(ChunkKey, &[u8], Vec<Id>)> = Vec::new();
    // The entries after the last chunk of `out`: the first one, and a
    // cursor at the following ones.
    let mut next: Option<(ChunkKey, &[u8])> = None;
    let mut cursor = None;
    for &(cell, id) in pairs {
        let k = chunk_key(cell, id);
        if let Some((s, _, ids)) = out.last_mut() {
            if *s <= k && next.is_none_or(|(n, _)| k < n) {
                ids.push(id);
                continue;
            }
        }
        // The chunk holding k: the last one starting at or before it.
        let mut found = None;
        if let Some(it) = cursor.as_mut() {
            for _ in 0..STEPS {
                let Some((nk, nv)) = next else { break };
                if nk > k {
                    break;
                }
                next = entry(it)?;
                if next.is_none_or(|(n, _)| k < n) {
                    found = Some((nk, nv));
                    break;
                }
            }
        }
        let (sk, v) = match found {
            Some(f) => f,
            None => {
                let Some((sk, v)) = db.get_lower_than_or_equal_to(txn, &k)? else {
                    continue;
                };
                let sk = to_chunk_key(sk)?;
                let mut it = db.range(txn, &(Bound::Excluded(&sk[..]), Bound::Unbounded))?;
                next = entry(&mut it)?;
                cursor = Some(it);
                (sk, v)
            }
        };
        out.push((sk, v, vec![id]));
    }
    for (_, _, ids) in out.iter_mut() {
        ids.sort_unstable();
        ids.dedup();
    }
    Ok(out)
}

/// Buckets of the id index picked on the thread pool as one item.
const LOOKUP_GROUP: usize = 64;

/// Fewer buckets than this are picked on the calling thread.
const LOOKUP_PAR_MIN: usize = 512;

/// `look_up` first times the lookups of this many ids, spread over all of
/// them, when they lie in more than twice as many buckets. It reads on several
/// threads when more than one took longer than `LOOKUP_COLD`: a lookup in
/// memory takes about a microsecond, a read from an SSD 50 or more.
const LOOKUP_PROBE: usize = 8;
const LOOKUP_COLD: std::time::Duration = std::time::Duration::from_micros(20);

/// The buckets of the id index that hold the ids (sorted and unique): the
/// range of each bucket in `sorted` and its value. A bucket up to `STEPS`
/// entries after the last one is reached by stepping a cursor, which
/// costs less than a search from the root of the tree (the nodes of the
/// ways of a town lie in neighbouring buckets).
fn id_buckets<'t>(
    db: Database<Bytes, Bytes>,
    txn: &'t RoTxn,
    sorted: &[Id],
) -> Result<Vec<(std::ops::Range<usize>, &'t [u8])>> {
    const STEPS: u64 = 4;
    let mut out = Vec::new();
    // a cursor after the bucket `at`
    let mut cursor: Option<heed::RoRange<Bytes, Bytes>> = None;
    let mut at = 0u64;
    let mut ahead = ReadAhead::default();
    let mut i = 0;
    while i < sorted.len() {
        let (start, bucket) = (i, sorted[i] >> codec::ID_BUCKET_BITS);
        while i < sorted.len() && sorted[i] >> codec::ID_BUCKET_BITS == bucket {
            i += 1;
        }
        let mut found = None;
        let mut stepped = false;
        if let Some(it) = cursor
            .as_mut()
            .filter(|_| bucket > at && bucket - at <= STEPS)
        {
            for _ in 0..STEPS {
                match it.next() {
                    Some(e) => {
                        let (k, v) = e?;
                        ahead.at(k);
                        let k = u64::from_be_bytes(
                            k.try_into()
                                .map_err(|_| anyhow::anyhow!("corrupt id index key"))?,
                        );
                        at = k;
                        if k == bucket {
                            found = Some(v);
                        }
                        if k >= bucket {
                            break;
                        }
                    }
                    None => {
                        at = u64::MAX;
                        break;
                    }
                }
            }
            // the cursor is at or past the bucket now (keys are bucket
            // numbers, each step goes up by one at least); else search
            stepped = at >= bucket;
        }
        if !stepped {
            let key = bucket.to_be_bytes();
            let mut it = db.range(txn, &(Bound::Included(&key[..]), Bound::Unbounded))?;
            match it.next() {
                Some(e) => {
                    let (k, v) = e?;
                    ahead.at(k);
                    let k = u64::from_be_bytes(
                        k.try_into()
                            .map_err(|_| anyhow::anyhow!("corrupt id index key"))?,
                    );
                    at = k;
                    if k == bucket {
                        found = Some(v);
                    }
                }
                None => at = u64::MAX,
            }
            cursor = Some(it);
        }
        if let Some(v) = found {
            out.push((start..i, v));
        }
    }
    Ok(out)
}

/// (id, cell) of the ids found in the id index (ids sorted and unique).
/// The buckets are found on the calling thread (a transaction belongs to
/// one thread) and, when there are many, picked on the thread pool.
fn lookup_cells(db: Database<Bytes, Bytes>, txn: &RoTxn, sorted: &[Id]) -> Result<Vec<(Id, Cell)>> {
    let buckets = id_buckets(db, txn, sorted)?;
    let pick =
        |part: &[(std::ops::Range<usize>, &[u8])], out: &mut Vec<(Id, Cell)>| -> Result<()> {
            let mut wanted: Vec<u16> = Vec::new();
            for (range, v) in part {
                let ids = &sorted[range.clone()];
                wanted.clear();
                wanted.extend(
                    ids.iter()
                        .map(|id| (id & ((1 << codec::ID_BUCKET_BITS) - 1)) as u16),
                );
                codec::pick_id_bucket(v, &wanted, |j, c| out.push((ids[j], c)))?;
            }
            Ok(())
        };
    let mut out = Vec::with_capacity(sorted.len());
    if buckets.len() < LOOKUP_PAR_MIN {
        pick(&buckets, &mut out)?;
        return Ok(out);
    }
    let groups: Vec<&[(std::ops::Range<usize>, &[u8])]> = buckets.chunks(LOOKUP_GROUP).collect();
    let parts = crate::exec::par_map(&groups, 2, |part| -> Result<Vec<(Id, Cell)>> {
        let mut found = Vec::with_capacity(part.iter().map(|(r, _)| r.len()).sum());
        pick(part, &mut found)?;
        Ok(found)
    });
    for part in parts {
        out.extend(part?);
    }
    Ok(out)
}

fn sorted_pairs(cells: impl IntoIterator<Item = (Id, Cell)>) -> Vec<(Cell, Id)> {
    let mut pairs: Vec<(Cell, Id)> = cells.into_iter().map(|(id, c)| (c, id)).collect();
    pairs.sort_unstable();
    pairs
}

fn member_key(mtype: ElemType, bucket: u64) -> [u8; 9] {
    let mut k = [0u8; 9];
    k[0] = mtype.code();
    k[1..].copy_from_slice(&bucket.to_be_bytes());
    k
}

/// A consistent read view of the database.
pub struct Snapshot<'e> {
    db: &'e Db,
    txn: RoTxn<'e>,
}

impl Snapshot<'_> {
    fn dump_table(
        &self,
        db: Database<Bytes, Bytes>,
        mut row: impl FnMut(&[u8], &[u8]) -> Result<()>,
    ) -> Result<()> {
        for item in db.iter(&self.txn)? {
            let (k, v) = item?;
            row(k, v)?;
        }
        Ok(())
    }

    fn dump_kind(&self, kind: Kind, lines: &mut Lines) -> Result<()> {
        let p = kind.prefix();
        let kd = self.db.k(kind);
        self.dump_data(kind, kd.data, lines)?;
        self.dump_table(kd.meta, |_, v| {
            lines.extend(
                codec::decode_meta(v, Pick::All)?
                    .iter()
                    .map(|m| format!("{p} meta {} {:?} {:?}", m.id, m.cell, m.meta)),
            );
            Ok(())
        })?;
        self.dump_ids(kd.ids, p, Index::Current, lines)?;
        self.dump_tags(kd.tags, p, "tags", lines)?;
        if let Some(a) = kd.attic {
            self.dump_tags(a.tags, p, "atags", lines)?;
            self.dump_attic(kind, a, lines)?;
        }
        Ok(())
    }

    fn dump_data(&self, kind: Kind, db: Database<Bytes, Bytes>, lines: &mut Lines) -> Result<()> {
        let p = kind.prefix();
        self.dump_table(db, |_, v| {
            match kind {
                Kind::Node => lines.extend(
                    codec::decode_nodes(v, Pick::All, true)?
                        .iter()
                        .map(|e| format!("{p} data {} {:?} {e:?}", e.id, e.cell())),
                ),
                Kind::Way => lines.extend(
                    codec::decode_ways(v, Pick::All, true)?
                        .iter()
                        .map(|e| format!("{p} data {} {:?} {e:?}", e.id, e.cell())),
                ),
                Kind::Area => lines.extend(
                    codec::decode_areas(v, Pick::All)?
                        .iter()
                        .map(|e| format!("{p} data {} {:?} {e:?}", e.id, e.cell())),
                ),
                Kind::Relation => lines.extend(
                    codec::decode_relations(v, Pick::All, true)?
                        .iter()
                        .map(|e| format!("{p} data {} {:?} {e:?}", e.id, e.cell())),
                ),
            }
            Ok(())
        })
    }

    fn dump_ids(
        &self,
        db: Database<Bytes, Bytes>,
        p: &str,
        index: Index,
        lines: &mut Lines,
    ) -> Result<()> {
        self.dump_table(db, |k, v| {
            let base = u64::from_be_bytes(k.try_into()?) << codec::ID_BUCKET_BITS;
            match index {
                Index::Current => lines.extend(
                    codec::decode_id_bucket(v)?
                        .iter()
                        .map(|(lo, c)| format!("{p} ids {} {c:?}", base | *lo as u64)),
                ),
                Index::Attic => lines.extend(
                    codec::decode_attic_ids(v)?
                        .iter()
                        .map(|(lo, c, e)| format!("{p} aids {} {c:?} {e}", base | *lo as u64)),
                ),
            }
            Ok(())
        })
    }

    fn dump_tags(
        &self,
        db: Database<Bytes, Bytes>,
        p: &str,
        name: &str,
        lines: &mut Lines,
    ) -> Result<()> {
        self.dump_table(db, |k, v| {
            let (kv, cell) = k.split_at(k.len() - 5);
            let kv = String::from_utf8_lossy(kv);
            for (cell, ids) in codec::decode_tag_entry(Cell::from_bytes(cell), v)? {
                lines.extend(
                    ids.iter()
                        .map(|id| format!("{p} {name} {kv:?} {cell:?} {id}")),
                );
            }
            Ok(())
        })
    }

    fn dump_attic(&self, kind: Kind, a: AtticDbs, lines: &mut Lines) -> Result<()> {
        let p = kind.prefix();
        self.dump_table(a.data, |_, v| match kind {
            Kind::Node => lines.states::<Node>(p, v),
            Kind::Way => lines.states::<Way>(p, v),
            Kind::Relation => lines.states::<Relation>(p, v),
            Kind::Area => unreachable!("only nodes, ways and relations have attic records"),
        })?;
        self.dump_ids(a.ids, p, Index::Attic, lines)?;
        self.dump_table(a.changes, |k, v| {
            let hour = u64::from_be_bytes(k.try_into()?);
            for (sec, mut ids) in codec::decode_change_bucket(v)? {
                ids.sort_unstable();
                ids.dedup();
                let at = hour | sec as u64;
                lines.extend(ids.iter().map(|id| format!("{p} changes {at} {id}")));
            }
            Ok(())
        })
    }

    fn dump_shared(&self, lines: &mut Lines) -> Result<()> {
        self.dump_table(self.db.area_blocks, |k, v| {
            let (tile, id) = (
                u32::from_be_bytes(k[..4].try_into()?),
                u32::from_be_bytes(k[4..].try_into()?),
            );
            lines.push(format!(
                "a blocks {tile} {id} {:?}",
                codec::decode_area_blocks(v)?
            ));
            Ok(())
        })?;
        self.dump_members(self.db.relmembers, "relmembers", lines)?;
        if let Some(db) = self.db.arelmembers {
            self.dump_members(db, "arelmembers", lines)?;
        }
        self.dump_table(self.db.pending, |k, _| {
            lines.push(format!("pending {k:?}"));
            Ok(())
        })?;
        self.dump_table(self.db.users, |k, v| {
            lines.push(format!("user {k:?} {}", String::from_utf8_lossy(v)));
            Ok(())
        })?;
        self.dump_table(self.db.info, |k, v| {
            lines.push(format!(
                "info {} {}",
                String::from_utf8_lossy(k),
                String::from_utf8_lossy(v)
            ));
            Ok(())
        })
    }

    fn dump_members(
        &self,
        db: Database<Bytes, Bytes>,
        name: &str,
        lines: &mut Lines,
    ) -> Result<()> {
        self.dump_table(db, |k, v| {
            let bucket = u64::from_be_bytes(k[1..].try_into()?);
            lines.extend(
                codec::decode_member_bucket(v)?
                    .iter()
                    .map(|(lo, rel)| format!("{name} {} {} {rel}", k[0], bucket << 8 | *lo as u64)),
            );
            Ok(())
        })
    }
}

impl<'e> Snapshot<'e> {
    /// A second read transaction on the same data, for a scan on another
    /// thread (a transaction is used by one thread at a time). None when a
    /// commit came in between, or no reader slot is free.
    pub fn sibling(&self) -> Result<Option<Snapshot<'e>>> {
        let Ok(s) = self.db.snapshot() else {
            return Ok(None);
        };
        Ok((s.info(COMMITS)? == self.info(COMMITS)?).then_some(s))
    }

    /// A sibling for each free thread of the index pool. None when there is
    /// none or one cannot be opened on the same data.
    fn siblings(&self) -> Result<Option<(Vec<Snapshot<'e>>, Release<'e>)>> {
        let free = &self.db.free_index_threads;
        let got = free.swap(0, SeqCst);
        let release = Release(free, got);
        let snaps: Option<Vec<_>> = (0..got).map(|_| self.sibling()).collect::<Result<_>>()?;
        Ok(snaps.filter(|s| !s.is_empty()).map(|s| (s, release)))
    }

    pub fn info(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .db
            .info
            .get(&self.txn, key.as_bytes())?
            .map(|v| String::from_utf8_lossy(v).into_owned()))
    }

    pub fn user_name(&self, uid: u32) -> Result<Option<String>> {
        Ok(self
            .db
            .users
            .get(&self.txn, &uid.to_be_bytes())?
            .map(|v| String::from_utf8_lossy(v).into_owned()))
    }

    /// Chunks that may hold elements in the cell ranges, each once; decode
    /// them with `Pick::Cells(ranges)`.
    pub fn chunks_in_ranges(&self, kind: Kind, ranges: &[CodeRange]) -> Result<Vec<&[u8]>> {
        chunks_in_ranges(self.db.k(kind).data, &self.txn, ranges)
    }

    /// `chunks_in_ranges` for the meta data of the elements.
    pub fn meta_chunks_in_ranges(&self, kind: Kind, ranges: &[CodeRange]) -> Result<Vec<&[u8]>> {
        chunks_in_ranges(self.db.k(kind).meta, &self.txn, ranges)
    }

    /// Number of chunks of a kind (from the LMDB statistics, O(1)).
    pub fn chunk_count(&self, kind: Kind) -> Result<u64> {
        Ok(self.db.k(kind).data.len(&self.txn)?)
    }

    /// Every chunk of a kind, borrowed from the memory map.
    pub fn all_chunks(&self, kind: Kind) -> Result<Vec<&[u8]>> {
        let mut out = Vec::new();
        for item in self.db.k(kind).data.iter(&self.txn)? {
            out.push(item?.1);
        }
        Ok(out)
    }

    /// Look up the cells of the given ids (ids need not be sorted).
    pub fn cells_of(&self, kind: Kind, ids: &[Id]) -> Result<Vec<(Id, Cell)>> {
        let mut sorted: Vec<Id> = ids.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        let db = self.db.k(kind).ids;
        self.look_up(&sorted, codec::ID_BUCKET_BITS, |snap, ids| {
            lookup_cells(db, &snap.txn, ids)
        })
    }

    /// `f` over the ids (sorted and unique) of an index with buckets of
    /// 2^`bits` ids: on this thread, or in groups on several threads when the
    /// index has to be read from disk (`LOOKUP_PROBE`). The results are in
    /// the order of the ids.
    fn look_up<T: Send>(
        &self,
        sorted: &[Id],
        bits: u32,
        f: impl Fn(&Snapshot<'e>, &[Id]) -> Result<Vec<T>> + Sync,
    ) -> Result<Vec<T>> {
        let buckets = 1 + sorted
            .windows(2)
            .filter(|w| w[0] >> bits != w[1] >> bits)
            .take(LOOKUP_PROBE * 2)
            .count();
        if buckets > LOOKUP_PROBE * 2 {
            let mut slow = 0;
            for id in sorted
                .iter()
                .step_by(sorted.len() / LOOKUP_PROBE)
                .take(LOOKUP_PROBE)
            {
                let start = std::time::Instant::now();
                f(self, std::slice::from_ref(id))?;
                slow += usize::from(start.elapsed() > LOOKUP_COLD);
            }
            // one alone can be a thread that had to wait for its turn
            if slow > 1 {
                return self.look_up_par(sorted, f);
            }
        }
        f(self, sorted)
    }

    /// `look_up` on several threads: the pages of an index are read from disk
    /// one at a time per thread, and the nodes of a large relation lie on
    /// hundreds of them.
    fn look_up_par<T: Send>(
        &self,
        sorted: &[Id],
        f: impl Fn(&Snapshot<'e>, &[Id]) -> Result<Vec<T>> + Sync,
    ) -> Result<Vec<T>> {
        use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
        let Some((snaps, _release)) = self.siblings()? else {
            return f(self, sorted);
        };
        let groups: Vec<&[Id]> = sorted
            .chunks(sorted.len().div_ceil((snaps.len() + 1) * 4).max(1))
            .collect();
        let next = AtomicUsize::new(0);
        let mut parts = self.with_siblings(snaps, |_, snap| {
            let mut out = Vec::new();
            loop {
                let i = next.fetch_add(1, Relaxed);
                let Some(ids) = groups.get(i) else {
                    return Ok(out);
                };
                out.push((i, f(snap, ids)?));
            }
        })?;
        parts.sort_unstable_by_key(|p| p.0);
        Ok(parts.into_iter().flat_map(|p| p.1).collect())
    }

    /// Chunks holding elements at known (cell, id) positions, with the ids
    /// each holds (sorted).
    pub fn chunks_at(
        &self,
        kind: Kind,
        mut pairs: Vec<(Cell, Id)>,
    ) -> Result<Vec<(&[u8], Vec<Id>)>> {
        pairs.sort_unstable();
        pairs.dedup();
        Ok(chunks_for_pairs(self.db.k(kind).data, &self.txn, &pairs)?
            .into_iter()
            .map(|(_, v, ids)| (v, ids))
            .collect())
    }

    /// Chunks that hold the given ids, with the ids each holds (sorted).
    pub fn chunks_with_ids(&self, kind: Kind, ids: &[Id]) -> Result<Vec<(&[u8], Vec<Id>)>> {
        let pairs = sorted_pairs(self.cells_of(kind, ids)?);
        Ok(chunks_for_pairs(self.db.k(kind).data, &self.txn, &pairs)?
            .into_iter()
            .map(|(_, v, ids)| (v, ids))
            .collect())
    }

    /// Meta data of the given elements.
    pub fn metas(&self, kind: Kind, ids: &[Id]) -> Result<Vec<(Id, Meta)>> {
        let mut out = Vec::with_capacity(ids.len());
        for (v, want) in self.meta_chunks(kind, ids)? {
            out.extend(
                codec::decode_meta(v, Pick::Ids(&want))?
                    .into_iter()
                    .map(|m| (m.id, m.meta)),
            );
        }
        Ok(out)
    }

    /// Meta data chunks holding the given elements, with the ids each holds
    /// (sorted), for decoding with `codec::decode_meta`.
    pub fn meta_chunks(&self, kind: Kind, ids: &[Id]) -> Result<Vec<(&[u8], Vec<Id>)>> {
        let pairs = sorted_pairs(self.cells_of(kind, ids)?);
        Ok(chunks_for_pairs(self.db.k(kind).meta, &self.txn, &pairs)?
            .into_iter()
            .map(|(_, v, ids)| (v, ids))
            .collect())
    }

    /// Meta data chunks of elements at known (cell, id) positions (meta
    /// data lies under the cell of its element), with the ids each holds
    /// (sorted): `meta_chunks` without the id index. `pairs` are sorted
    /// and unique; the chunks take them in order, each a run of them.
    pub fn meta_chunks_at(
        &self,
        kind: Kind,
        pairs: &[(Cell, Id)],
    ) -> Result<Vec<(&[u8], Vec<Id>)>> {
        Ok(chunks_for_pairs(self.db.k(kind).meta, &self.txn, pairs)?
            .into_iter()
            .map(|(_, v, ids)| (v, ids))
            .collect())
    }

    /// Tag index entries of `key` (and `value`), optionally only in cells
    /// of `ranges` (sorted by level and start, as `CodeRange` lists are).
    /// `f(value, cell, ids)` is called per cell; it can skip the rest of the
    /// current value or stop the scan. Cells outside the ranges are skipped
    /// by seeking.
    pub fn scan_tags(
        &self,
        kind: Kind,
        index: Index,
        key: &str,
        value: Option<&str>,
        ranges: Option<&[CodeRange]>,
        f: impl FnMut(&[u8], Cell, &[Id]) -> Result<Scan>,
    ) -> Result<()> {
        let mut prefix = Vec::new();
        index_part(key, &mut prefix);
        self.scan_tags_raw(kind, index, &prefix, value, ranges, f)
    }

    /// `scan_tags` for a key as stored in the index (see `index_part`).
    pub fn scan_tags_raw(
        &self,
        kind: Kind,
        index: Index,
        key: &[u8],
        value: Option<&str>,
        ranges: Option<&[CodeRange]>,
        mut f: impl FnMut(&[u8], Cell, &[Id]) -> Result<Scan>,
    ) -> Result<()> {
        if ranges.is_some_and(|r| r.is_empty()) {
            return Ok(());
        }
        let db = self.db.tag_db(kind, index)?;
        let mut kp = key.to_vec();
        kp.push(0);
        if let Some(v) = value {
            let mut p = kp.clone();
            index_part(v, &mut p);
            p.push(0);
            self.scan_value(db, kp.len(), &p, ranges, None, &mut f)?;
            return Ok(());
        }
        self.scan_tag_values(kind, index, key, b"", ranges, |_| Scan::Next, &mut f)?;
        Ok(())
    }

    /// Tag index entries of `key` (as stored, see `index_part`) whose value
    /// starts with one of `prefixes` (all values if None). `accept` is
    /// asked once per value: `Next` reads its entries, `SkipValue` steps
    /// over them, `Stop` ends the scan. As `scan_tags_raw` otherwise;
    /// returns `Stop` if a callback stopped the scan.
    pub fn scan_tags_matching(
        &self,
        kind: Kind,
        index: Index,
        key: &[u8],
        prefixes: Option<&[Vec<u8>]>,
        ranges: Option<&[CodeRange]>,
        mut accept: impl FnMut(&[u8]) -> Scan,
        mut f: impl FnMut(&[u8], Cell, &[Id]) -> Result<Scan>,
    ) -> Result<Scan> {
        match prefixes {
            None => self.scan_tag_values(kind, index, key, b"", ranges, &mut accept, &mut f),
            Some(ps) => {
                for p in ps {
                    if self.scan_tag_values(kind, index, key, p, ranges, &mut accept, &mut f)?
                        == Scan::Stop
                    {
                        return Ok(Scan::Stop);
                    }
                }
                Ok(Scan::Next)
            }
        }
    }

    /// The (cell, id) pairs of the values of `key` (with one of `prefixes`)
    /// that pass `accept`, in cells in `ranges`, that `keep` adds, read on
    /// this thread and the free ones of the index pool: the pages of a key
    /// with many values are mostly read from disk, one at a time per thread.
    /// Each thread has its own read transaction on this snapshot. The
    /// prefixes are the first parts; a thread without one takes the upper
    /// half of what another thread has left (by byte order of the values).
    /// The pairs are in no particular order. None when no thread is free or
    /// another transaction cannot be opened on the same data. `stop` ends the
    /// scan early (out of time); so does a count of pairs over `max`, and then
    /// more than `max` are returned.
    #[allow(clippy::too_many_arguments)]
    pub fn scan_tags_par(
        &self,
        kind: Kind,
        key: &[u8],
        prefixes: Option<&[Vec<u8>]>,
        ranges: Option<&[CodeRange]>,
        max: usize,
        stop: impl Fn() -> bool + Sync,
        accept: impl Fn(&[u8]) -> bool + Sync,
        keep: impl Fn(Cell, &[Id], &mut Vec<(Cell, Id)>) + Sync,
    ) -> Result<Option<Vec<(Cell, Id)>>> {
        let Some((snaps, _release)) = self.siblings()? else {
            return Ok(None);
        };
        let got = snaps.len();
        let vstart = key.len() + 1;
        let empty = [Vec::new()];
        let parts: Vec<(Vec<u8>, Vec<u8>)> = prefixes
            .unwrap_or(&empty)
            .iter()
            .map(|p| {
                let within = [key, &[0], p].concat();
                let hi = successor(&within);
                (within, hi)
            })
            .collect();
        let parts = TagParts {
            todo: Mutex::new(parts),
            running: (0..=got).map(|_| Mutex::new(Part::default())).collect(),
            busy: AtomicUsize::new(0),
        };
        // Pairs kept by all threads; past `max` every thread stops.
        let kept = AtomicUsize::new(0);
        let halt = || kept.load(SeqCst) > max || stop();
        self.with_siblings(snaps, |i, snap| {
            let mut out = Vec::new();
            // Count both values and entries, checking the limits every 4096 visits.
            let visited = std::cell::Cell::new(0u32);
            let tick = || {
                visited.set(visited.get().wrapping_add(1));
                visited.get() % 4096 == 0 && halt()
            };
            let select = |val: &[u8]| match (tick(), accept(val)) {
                (true, _) => Scan::Stop,
                (false, true) => Scan::Next,
                (false, false) => Scan::SkipValue,
            };
            let mut collect = |_: &[u8], cell, ids: &[Id]| {
                if tick() {
                    return Ok(Scan::Stop);
                }
                let before = out.len();
                keep(cell, ids, &mut out);
                let new = out.len() - before;
                if new > 0 && kept.fetch_add(new, SeqCst) + new > max {
                    return Ok(Scan::Stop);
                }
                Ok(Scan::Next)
            };
            while let Some((lo, hi)) = parts.take(i, &halt) {
                let _active = ActivePart(&parts.running[i], &parts.busy);
                {
                    let mut part = parts.running[i].lock().unwrap();
                    part.at.clone_from(&lo);
                    part.hi = hi;
                }
                let scan = ValueScan {
                    vstart,
                    within: &lo[..vstart],
                    lo: &lo,
                    part: Some(&parts.running[i]),
                    ranges,
                };
                if snap.walk_values(kind, Index::Current, scan, select, &mut collect)? == Scan::Stop
                {
                    break;
                }
            }
            Ok(out)
        })
        .map(Some)
    }

    /// The results of `work` on this thread and, for each of `snaps`, on a
    /// thread of the index pool, in no particular order.
    fn with_siblings<T: Send>(
        &self,
        snaps: Vec<Snapshot<'e>>,
        work: impl Fn(usize, &Snapshot<'e>) -> Result<Vec<T>> + Sync,
    ) -> Result<Vec<T>> {
        let Some(pool) = self.db.index_pool() else {
            return work(0, self);
        };
        let results = Mutex::new(Vec::new());
        let (work, found) = (&work, &results);
        let own = pool.in_place_scope(|s| {
            for (i, snap) in snaps.into_iter().enumerate() {
                s.spawn(move |_| {
                    let result = catch_unwind(AssertUnwindSafe(|| work(i + 1, &snap)))
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("index read thread failed")));
                    found.lock().unwrap().push(result);
                });
            }
            work(0, self)
        });
        let mut out = own?;
        for r in results.into_inner().unwrap() {
            out.extend(r?);
        }
        Ok(out)
    }

    /// Walk the values of `key` that start with `prefix` in one pass of a
    /// cursor: each value is tested once with `accept` (see
    /// `scan_tags_matching`); the entries of accepted values go to `f`
    /// (cells in `ranges` only), those of other values are stepped over, or
    /// skipped with a seek when there are many.
    fn scan_tag_values(
        &self,
        kind: Kind,
        index: Index,
        key: &[u8],
        prefix: &[u8],
        ranges: Option<&[CodeRange]>,
        accept: impl FnMut(&[u8]) -> Scan,
        f: &mut impl FnMut(&[u8], Cell, &[Id]) -> Result<Scan>,
    ) -> Result<Scan> {
        let within = [key, &[0], prefix].concat();
        let scan = ValueScan {
            vstart: key.len() + 1,
            within: &within,
            lo: &within,
            part: None,
            ranges,
        };
        self.walk_values(kind, index, scan, accept, f)
    }

    /// The walk of `scan_tag_values` over the values whose entry prefix
    /// (`key 0 value 0`) starts with `within` and is not below `lo`; with
    /// `part`, also below its bound `hi`, which another thread may lower
    /// while the walk runs (`scan_tags_par`).
    fn walk_values(
        &self,
        kind: Kind,
        index: Index,
        scan: ValueScan,
        mut accept: impl FnMut(&[u8]) -> Scan,
        f: &mut impl FnMut(&[u8], Cell, &[Id]) -> Result<Scan>,
    ) -> Result<Scan> {
        if scan.ranges.is_some_and(|r| r.is_empty()) {
            return Ok(Scan::Next);
        }
        let db = self.db.tag_db(kind, index)?;
        let mut seek = scan.lo.to_vec();
        loop {
            let entries = db.range(&self.txn, &(Bound::Included(&seek[..]), Bound::Unbounded))?;
            let mut value = TagValue::default();
            let result = scan.visit(entries, &mut value, &mut accept, f)?;
            if result != Scan::SkipValue {
                return Ok(result);
            }
            if value.wanted
                && self.scan_value(db, scan.vstart, value.prefix, scan.ranges, value.visited, f)?
                    == Scan::Stop
            {
                return Ok(Scan::Stop);
            }
            seek = successor(value.prefix);
        }
    }

    /// Visit the entries of one (key, value) prefix `p`; the value starts at
    /// `vstart`. With `after`, only entries after that key. Returns `Stop`
    /// if the callback stopped the scan.
    fn scan_value(
        &self,
        db: Database<Bytes, Bytes>,
        vstart: usize,
        p: &[u8],
        ranges: Option<&[CodeRange]>,
        after: Option<&[u8]>,
        f: &mut impl FnMut(&[u8], Cell, &[Id]) -> Result<Scan>,
    ) -> Result<Scan> {
        let Some(ranges) = ranges else {
            let mut ahead = ReadAhead::default();
            for item in db.prefix_iter(&self.txn, p)? {
                let (k, v) = item?;
                ahead.at(k);
                if k.len() != p.len() + 5 || after.is_some_and(|a| k <= a) {
                    continue;
                }
                match visit_entry(p, vstart, k, v, None, f)? {
                    Scan::Next => {}
                    s => return Ok(s),
                }
            }
            return Ok(Scan::Next);
        };
        // The entries of the value along the ranges (`walk_ranges`).
        let past = successor(p);
        let upper = if past.is_empty() {
            Bound::Unbounded
        } else {
            Bound::Excluded(&past[..])
        };
        let key = |r: &CodeRange, high: bool, k: &mut Vec<u8>| {
            k.clear();
            k.extend_from_slice(p);
            k.extend_from_slice(
                &Cell {
                    level: r.level,
                    code: if high { r.hi } else { r.lo },
                }
                .to_bytes(),
            );
        };
        let whole = |k: &[u8]| k.len() == p.len() + 5;
        let mut end = Scan::Next;
        walk_ranges(
            db,
            &self.txn,
            upper,
            after,
            ranges,
            true,
            p.len(),
            key,
            |k| k.starts_with(p) && whole(k),
            |k, v| {
                if whole(k) {
                    end = visit_entry(p, vstart, k, v, Some(ranges), f)?;
                }
                Ok(end == Scan::Next)
            },
        )?;
        Ok(end)
    }

    /// Distinct tag keys of a kind (walks the index by seeking past each key).
    pub fn tag_keys(&self, kind: Kind, index: Index) -> Result<Vec<Vec<u8>>> {
        let db = self.db.tag_db(kind, index)?;
        let mut out = Vec::new();
        let mut start: Vec<u8> = Vec::new();
        loop {
            let bounds: (Bound<&[u8]>, Bound<&[u8]>) = if start.is_empty() {
                (Bound::Unbounded, Bound::Unbounded)
            } else {
                (Bound::Included(&start[..]), Bound::Unbounded)
            };
            let mut it = db.range(&self.txn, &bounds)?;
            let Some(item) = it.next() else { break };
            let (k, _) = item?;
            let Some(z) = memchr0(k) else { break };
            let key = k[..z].to_vec();
            start = key.clone();
            start.push(1);
            out.push(key);
        }
        Ok(out)
    }

    /// The ids in `n` id buckets picked at random (with `seed`), a sample
    /// for consistency checks; all ids for `n = 0`.
    pub fn sample_ids(&self, kind: Kind, n: usize, seed: u64) -> Result<Vec<Id>> {
        let db = self.db.k(kind).ids;
        let mut out = Vec::new();
        let add = |k: &[u8], v: &[u8], out: &mut Vec<Id>| -> Result<()> {
            let bucket = u64::from_be_bytes(k.try_into().context("bad id bucket key")?);
            out.extend(
                codec::decode_id_bucket(v)?
                    .into_iter()
                    .map(|(lo, _)| bucket << codec::ID_BUCKET_BITS | lo as u64),
            );
            Ok(())
        };
        if n == 0 {
            for item in db.iter(&self.txn)? {
                let (k, v) = item?;
                add(k, v, &mut out)?;
            }
            return Ok(out);
        }
        let Some((last, _)) = db.last(&self.txn)? else {
            return Ok(out);
        };
        let max = u64::from_be_bytes(last.try_into().context("bad id bucket key")?);
        let mut x = seed | 1;
        let mut seen = BTreeSet::new();
        for _ in 0..n {
            // xorshift64
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            if let Some((k, v)) =
                db.get_greater_than_or_equal_to(&self.txn, &(x % (max + 1)).to_be_bytes())?
            {
                if seen.insert(k.to_vec()) {
                    add(k, v, &mut out)?;
                }
            }
        }
        out.sort_unstable();
        Ok(out)
    }

    /// Ways recorded as waiting for the node `node`.
    pub fn pending_ways(&self, node: Id) -> Result<Vec<Id>> {
        let mut out = Vec::new();
        for item in self
            .db
            .pending
            .prefix_iter(&self.txn, &node.to_be_bytes()[..])?
        {
            let (k, _) = item?;
            out.extend(
                k.get(8..16)
                    .and_then(|b| b.try_into().ok())
                    .map(u64::from_be_bytes),
            );
        }
        Ok(out)
    }

    /// Relations having one of the given elements as member.
    pub fn relations_with_members(
        &self,
        index: Index,
        mtype: ElemType,
        ids: &[Id],
    ) -> Result<Vec<Id>> {
        let db = self.db.member_db(index)?;
        let mut sorted = ids.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        let mut out = self.look_up(&sorted, 8, |snap, ids| {
            let mut out = Vec::new();
            let mut i = 0;
            while i < ids.len() {
                let bucket = ids[i] >> 8;
                let j = i + ids[i..].partition_point(|id| id >> 8 == bucket);
                if let Some(v) = db.get(&snap.txn, &member_key(mtype, bucket))? {
                    for (lo, rel) in codec::decode_member_bucket(v)? {
                        if ids[i..j].binary_search(&(bucket << 8 | lo as u64)).is_ok() {
                            out.push(rel);
                        }
                    }
                }
                i = j;
            }
            Ok(out)
        })?;
        out.sort_unstable();
        out.dedup();
        Ok(out)
    }

    pub fn count_chunks(&self, kind: Kind) -> Result<u64> {
        Ok(self.db.k(kind).data.len(&self.txn)?)
    }

    /// Whether this database keeps attic data.
    pub fn has_attic(&self) -> Result<bool> {
        Ok(
            self.db.info.get(&self.txn, b"attic".as_slice())? == Some(b"1".as_slice())
                && self.db.k(Kind::Node).attic.is_some(),
        )
    }

    /// For the given ids (sorted, unique): the cells with attic records and
    /// the latest `expires` in each. Ids without attic records do not have an entry.
    pub fn attic_cells(&self, kind: Kind, sorted: &[Id]) -> Result<Vec<(Id, Cell, Stamp)>> {
        let db = self.db.a(kind)?.ids;
        let mut out = Vec::new();
        let mut i = 0;
        while i < sorted.len() {
            let bucket = sorted[i] >> codec::ID_BUCKET_BITS;
            let entries = match db.get(&self.txn, &bucket.to_be_bytes())? {
                Some(v) => codec::decode_attic_ids(v)?,
                None => Vec::new(),
            };
            while i < sorted.len() && sorted[i] >> codec::ID_BUCKET_BITS == bucket {
                let lo = (sorted[i] & ((1 << codec::ID_BUCKET_BITS) - 1)) as u16;
                let start = entries.partition_point(|e| e.0 < lo);
                for e in entries[start..].iter().take_while(|e| e.0 == lo) {
                    out.push((sorted[i], e.1, e.2));
                }
                i += 1;
            }
        }
        Ok(out)
    }

    /// Attic chunks holding records at known (cell, id) positions, with the
    /// ids each holds (sorted).
    pub fn attic_chunks_at(
        &self,
        kind: Kind,
        mut pairs: Vec<(Cell, Id)>,
    ) -> Result<Vec<(&[u8], Vec<Id>)>> {
        pairs.sort_unstable();
        pairs.dedup();
        Ok(chunks_for_pairs(self.db.a(kind)?.data, &self.txn, &pairs)?
            .into_iter()
            .map(|(_, v, ids)| (v, ids))
            .collect())
    }

    /// Attic chunks that may hold records in the cell ranges.
    pub fn attic_chunks_in_ranges(&self, kind: Kind, ranges: &[CodeRange]) -> Result<Vec<&[u8]>> {
        chunks_in_ranges(self.db.a(kind)?.data, &self.txn, ranges)
    }

    /// Every attic chunk of a kind.
    pub fn attic_all_chunks(&self, kind: Kind) -> Result<Vec<&[u8]>> {
        let mut out = Vec::new();
        for item in self.db.a(kind)?.data.iter(&self.txn)? {
            out.push(item?.1);
        }
        Ok(out)
    }

    /// Ids changed in `since..until`, sorted and unique. Check the caller's
    /// limits before reading each bucket and growing the accumulated list.
    pub fn changed_ids(
        &self,
        kind: Kind,
        since: Stamp,
        until: Stamp,
        mut account: impl FnMut(usize) -> Result<()>,
    ) -> Result<Vec<Id>> {
        let db = self.db.a(kind)?.changes;
        let (lo, hi) = (
            (since & !codec::CHANGE_SECONDS).to_be_bytes(),
            until.to_be_bytes(),
        );
        let mut out = Vec::new();
        for item in db.range(
            &self.txn,
            &(Bound::Included(&lo[..]), Bound::Excluded(&hi[..])),
        )? {
            account(0)?;
            let (k, v) = item?;
            let hour = u64::from_be_bytes(k.try_into()?);
            for (sec, ids) in codec::decode_change_bucket(v)? {
                let at = hour | sec as u64;
                if since <= at && at < until {
                    account(ids.len())?;
                    out.extend(ids);
                }
            }
        }
        out.sort_unstable();
        out.dedup();
        Ok(out)
    }

    /// All area blocks in a block tile: (area id, polylines), ascending id.
    pub fn area_blocks_in_tile(&self, tile: u32) -> Result<Vec<(u32, Vec<Vec<(u32, i32)>>)>> {
        let mut out = Vec::new();
        for item in self
            .db
            .area_blocks
            .prefix_iter(&self.txn, &tile.to_be_bytes()[..])?
        {
            let (k, v) = item?;
            out.push((
                u32::from_be_bytes(k[4..8].try_into().unwrap()),
                codec::decode_area_blocks(v)?,
            ));
        }
        Ok(out)
    }

    /// Blocks of one area in one tile.
    pub fn area_blocks(&self, tile: u32, id: u32) -> Result<Option<Vec<Vec<(u32, i32)>>>> {
        match self
            .db
            .area_blocks
            .get(&self.txn, &area_block_key(tile, id))?
        {
            Some(v) => Ok(Some(codec::decode_area_blocks(v)?)),
            None => Ok(None),
        }
    }

    /// All uids whose stored user name equals one of `names`.
    pub fn uids_for_names(&self, names: &[String]) -> Result<Vec<u32>> {
        let mut out = Vec::new();
        for item in self.db.users.iter(&self.txn)? {
            let (k, v) = item?;
            if names.iter().any(|n| n.as_bytes() == v) {
                out.push(u32::from_be_bytes(k[..4].try_into().unwrap()));
            }
        }
        Ok(out)
    }
}

/// The chunk of a table holding a key position.
pub struct ChunkSpan {
    /// Key of the chunk; `None` before the first chunk.
    pub key: Option<ChunkKey>,
    pub value: Option<Vec<u8>>,
    /// Key of the following chunk, if any.
    pub next: Option<ChunkKey>,
}

/// Tables written in key order by bulk loads (`WriteTxn::append`).
#[derive(Clone, Copy, Debug)]
pub enum Raw {
    Chunks(Table),
    Ids(Kind),
    Tags(Kind),
    RelMembers,
    Pending,
    AreaBlocks,
    Changes(Kind),
    AtticIds(Kind),
    AtticTags(Kind),
    AtticRelMembers,
}

/// A change of the latest `expires` of an id in a cell.
#[derive(Clone, Copy)]
enum AtticCell {
    /// New records: the stored value, if any, or this one if it is later.
    AtLeast(Stamp),
    /// Records were cut back: this value, or no entry at all.
    Exactly(Option<Stamp>),
}

impl AtticCell {
    /// This change after `earlier`.
    fn after(self, earlier: AtticCell) -> AtticCell {
        match (earlier, self) {
            (_, c @ AtticCell::Exactly(_)) => c,
            (AtticCell::AtLeast(a), AtticCell::AtLeast(b)) => AtticCell::AtLeast(a.max(b)),
            (AtticCell::Exactly(a), AtticCell::AtLeast(b)) => {
                AtticCell::Exactly(Some(a.map_or(b, |a| a.max(b))))
            }
        }
    }

    /// Apply to the entries of a bucket.
    fn apply(self, entries: &mut BTreeMap<(u16, Cell), Stamp>, key: (u16, Cell)) {
        match self {
            AtticCell::AtLeast(s) => {
                let e = entries.entry(key).or_insert(s);
                *e = (*e).max(s);
            }
            AtticCell::Exactly(Some(s)) => {
                entries.insert(key, s);
            }
            AtticCell::Exactly(None) => {
                entries.remove(&key);
            }
        }
    }
}

/// Tag index changes of one (index, kind, key, value): cell -> (added, removed).
type TagChanges = BTreeMap<Cell, (Vec<Id>, Vec<Id>)>;

/// A write transaction with buffered index deltas.
pub struct WriteTxn<'e> {
    db: &'e Db,
    txn: RwTxn<'e>,
    /// (index, kind, tag prefix) -> changes
    tag_delta: BTreeMap<(Index, Kind, Vec<u8>), TagChanges>,
    /// (kind, bucket) -> id low bits -> new cell (None = removed)
    id_delta: BTreeMap<(Kind, u64), BTreeMap<u16, Option<Cell>>>,
    /// (index, member type, bucket) -> (member id low byte, relation) -> added
    member_delta: BTreeMap<(Index, u8, u64), BTreeMap<(u8, Id), bool>>,
    /// (kind, bucket) -> (id low bits, cell) -> change of the latest `expires`
    attic_id_delta: BTreeMap<(Kind, u64), BTreeMap<(u16, Cell), AtticCell>>,
    /// (kind, time) -> ids
    change_delta: BTreeMap<(Kind, Stamp), Vec<Id>>,
}

impl<'e> WriteTxn<'e> {
    pub fn set_info(&mut self, key: &str, value: &str) -> Result<()> {
        self.db
            .info
            .put(&mut self.txn, key.as_bytes(), value.as_bytes())?;
        Ok(())
    }

    pub fn info(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .db
            .info
            .get(&self.txn, key.as_bytes())?
            .map(|v| String::from_utf8_lossy(v).into_owned()))
    }

    pub fn set_user(&mut self, uid: u32, name: &str) -> Result<()> {
        let key = uid.to_be_bytes();
        if self.db.users.get(&self.txn, &key)? != Some(name.as_bytes()) {
            self.db.users.put(&mut self.txn, &key, name.as_bytes())?;
        }
        Ok(())
    }

    /// Cells for ids, honouring changes buffered in this transaction.
    pub fn cells_of(&self, kind: Kind, ids: &[Id]) -> Result<HashMap<Id, Cell>> {
        let mut sorted = ids.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        let db = self.db.k(kind).ids;
        let mut out = HashMap::with_capacity(sorted.len());
        let mut i = 0;
        while i < sorted.len() {
            let bucket = sorted[i] >> codec::ID_BUCKET_BITS;
            let entries = match db.get(&self.txn, &bucket.to_be_bytes())? {
                Some(v) => codec::decode_id_bucket(v)
                    .with_context(|| format!("decoding the {kind:?} id bucket {bucket}"))?,
                None => Vec::new(),
            };
            let delta = self.id_delta.get(&(kind, bucket));
            while i < sorted.len() && sorted[i] >> codec::ID_BUCKET_BITS == bucket {
                let lo = (sorted[i] & ((1 << codec::ID_BUCKET_BITS) - 1)) as u16;
                let cell = match delta.and_then(|d| d.get(&lo)) {
                    Some(c) => *c,
                    None => entries
                        .binary_search_by_key(&lo, |e| e.0)
                        .ok()
                        .map(|p| entries[p].1),
                };
                if let Some(c) = cell {
                    out.insert(sorted[i], c);
                }
                i += 1;
            }
        }
        Ok(out)
    }

    pub fn set_cell(&mut self, kind: Kind, id: Id, cell: Option<Cell>) {
        let lo = (id & ((1 << codec::ID_BUCKET_BITS) - 1)) as u16;
        self.id_delta
            .entry((kind, id >> codec::ID_BUCKET_BITS))
            .or_default()
            .insert(lo, cell);
    }

    pub fn tag_add(&mut self, kind: Kind, k: &str, v: &str, cell: Cell, id: Id) {
        self.tag_delta
            .entry((Index::Current, kind, tag_prefix(k, v)))
            .or_default()
            .entry(cell)
            .or_default()
            .0
            .push(id);
    }

    pub fn tag_remove(&mut self, kind: Kind, k: &str, v: &str, cell: Cell, id: Id) {
        self.tag_delta
            .entry((Index::Current, kind, tag_prefix(k, v)))
            .or_default()
            .entry(cell)
            .or_default()
            .1
            .push(id);
    }

    pub fn relmember_add(&mut self, mtype: ElemType, mid: Id, rel: Id) -> Result<()> {
        self.member_delta
            .entry((Index::Current, mtype.code(), mid >> 8))
            .or_default()
            .insert(((mid & 255) as u8, rel), true);
        Ok(())
    }

    pub fn relmember_remove(&mut self, mtype: ElemType, mid: Id, rel: Id) -> Result<()> {
        self.member_delta
            .entry((Index::Current, mtype.code(), mid >> 8))
            .or_default()
            .insert(((mid & 255) as u8, rel), false);
        Ok(())
    }

    /// Whether this database keeps attic data.
    pub fn has_attic(&self) -> Result<bool> {
        Ok(self.info("attic")?.as_deref() == Some("1"))
    }

    /// Keep attic data from now on.
    pub fn enable_attic(&mut self) -> Result<()> {
        self.set_info("attic", "1")?;
        self.set_info("format", FORMAT_ATTIC)
    }

    /// Record that `id` has attic records in `cell`, the latest expiring at `expires`.
    pub fn attic_cell_add(&mut self, kind: Kind, id: Id, cell: Cell, expires: Stamp) {
        self.attic_cell_change(kind, id, cell, AtticCell::AtLeast(expires));
    }

    /// Set the latest `expires` of `id` in `cell` after attic records were
    /// cut back; `None`: no records are left there.
    pub fn attic_cell_set(&mut self, kind: Kind, id: Id, cell: Cell, expires: Option<Stamp>) {
        self.attic_cell_change(kind, id, cell, AtticCell::Exactly(expires));
    }

    fn attic_cell_change(&mut self, kind: Kind, id: Id, cell: Cell, change: AtticCell) {
        let lo = (id & ((1 << codec::ID_BUCKET_BITS) - 1)) as u16;
        let bucket = self
            .attic_id_delta
            .entry((kind, id >> codec::ID_BUCKET_BITS))
            .or_default();
        let merged = bucket.get(&(lo, cell)).map_or(change, |e| change.after(*e));
        bucket.insert((lo, cell), merged);
    }

    /// Cells with attic records and the latest `expires` in each, per id,
    /// honouring changes buffered in this transaction.
    pub fn attic_cells(&self, kind: Kind, ids: &[Id]) -> Result<HashMap<Id, Vec<(Cell, Stamp)>>> {
        let db = self.db.a(kind)?.ids;
        let mut sorted = ids.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        let mut out: HashMap<Id, Vec<(Cell, Stamp)>> = HashMap::new();
        let mut i = 0;
        while i < sorted.len() {
            let bucket = sorted[i] >> codec::ID_BUCKET_BITS;
            let mut entries = self.stored_attic_ids(db, bucket)?;
            if let Some(d) = self.attic_id_delta.get(&(kind, bucket)) {
                for (k, c) in d {
                    c.apply(&mut entries, *k);
                }
            }
            while i < sorted.len() && sorted[i] >> codec::ID_BUCKET_BITS == bucket {
                let lo = (sorted[i] & ((1 << codec::ID_BUCKET_BITS) - 1)) as u16;
                let first = (lo, Cell { level: 0, code: 0 });
                let found: Vec<(Cell, Stamp)> = entries
                    .range(first..)
                    .take_while(|(k, _)| k.0 == lo)
                    .map(|(k, s)| (k.1, *s))
                    .collect();
                if !found.is_empty() {
                    out.insert(sorted[i], found);
                }
                i += 1;
            }
        }
        Ok(out)
    }

    fn stored_attic_ids(
        &self,
        db: Database<Bytes, Bytes>,
        bucket: u64,
    ) -> Result<BTreeMap<(u16, Cell), Stamp>> {
        let Some(v) = db.get(&self.txn, &bucket.to_be_bytes())? else {
            return Ok(BTreeMap::new());
        };
        let entries = codec::decode_attic_ids(v)?;
        Ok(entries.into_iter().map(|(lo, c, s)| ((lo, c), s)).collect())
    }

    pub fn attic_tag_add(&mut self, kind: Kind, k: &str, v: &str, cell: Cell, id: Id) {
        self.tag_delta
            .entry((Index::Attic, kind, tag_prefix(k, v)))
            .or_default()
            .entry(cell)
            .or_default()
            .0
            .push(id);
    }

    pub fn attic_relmember_add(&mut self, mtype: ElemType, mid: Id, rel: Id) {
        self.member_delta
            .entry((Index::Attic, mtype.code(), mid >> 8))
            .or_default()
            .insert(((mid & 255) as u8, rel), true);
    }

    /// Add `id` to the changelog at time `at`.
    pub fn change_add(&mut self, kind: Kind, at: Stamp, id: Id) {
        self.change_delta.entry((kind, at)).or_default().push(id);
    }

    /// Entries of a relation member bucket, with buffered changes applied.
    fn member_bucket(&self, mtype: u8, bucket: u64) -> Result<BTreeSet<(u8, Id)>> {
        let mut set = self.stored_members(self.db.relmembers, mtype, bucket)?;
        if let Some(d) = self.member_delta.get(&(Index::Current, mtype, bucket)) {
            change_members(&mut set, d);
        }
        Ok(set)
    }

    fn stored_members(
        &self,
        db: Database<Bytes, Bytes>,
        mtype: u8,
        bucket: u64,
    ) -> Result<BTreeSet<(u8, Id)>> {
        let key = member_key(ElemType::from_code(mtype), bucket);
        let Some(v) = db.get(&self.txn, &key)? else {
            return Ok(BTreeSet::new());
        };
        let entries = codec::decode_member_bucket(v)
            .with_context(|| format!("decoding the relation member bucket {mtype}/{bucket}"))?;
        Ok(entries.into_iter().collect())
    }

    /// Read each bucket once, including changes waiting for the next flush.
    pub(crate) fn collect_parent_relations(
        &self,
        mtype: ElemType,
        mut ids: Vec<Id>,
        out: &mut BTreeSet<Id>,
    ) -> Result<()> {
        ids.sort_unstable();
        ids.dedup();
        for group in ids.chunk_by(|a, b| *a >> 8 == *b >> 8) {
            let members = self.member_bucket(mtype.code(), group[0] >> 8)?;
            for id in group {
                let lo = (*id & 255) as u8;
                out.extend(members.range((lo, 0)..=(lo, Id::MAX)).map(|e| e.1));
            }
        }
        Ok(())
    }

    pub fn relations_with_member(&self, mtype: ElemType, id: Id) -> Result<Vec<Id>> {
        let lo = (id & 255) as u8;
        Ok(self
            .member_bucket(mtype.code(), id >> 8)?
            .range((lo, 0)..=(lo, Id::MAX))
            .map(|e| e.1)
            .collect())
    }

    /// Remember that `way` refers to the missing node `node`.
    pub fn pending_add(&mut self, node: Id, way: Id) -> Result<()> {
        self.db
            .pending
            .put(&mut self.txn, &pair_key(node, way), &[])?;
        Ok(())
    }

    pub fn pending_remove(&mut self, node: Id, way: Id) -> Result<()> {
        self.db
            .pending
            .delete(&mut self.txn, &pair_key(node, way))?;
        Ok(())
    }

    /// Ways that refer to `node` while it does not exist.
    pub fn pending_ways(&self, node: Id) -> Result<Vec<Id>> {
        let mut out = Vec::new();
        for item in self
            .db
            .pending
            .prefix_iter(&self.txn, &node.to_be_bytes()[..])?
        {
            let (k, _) = item?;
            out.extend(
                k.get(8..16)
                    .and_then(|b| b.try_into().ok())
                    .map(u64::from_be_bytes),
            );
        }
        Ok(out)
    }

    /// Chunks of a table holding records at known (cell, id) positions, with
    /// the ids each holds (sorted). Reads each chunk once and keeps nothing.
    pub fn chunks_at(&self, t: Table, mut pairs: Vec<(Cell, Id)>) -> Result<Vec<(&[u8], Vec<Id>)>> {
        pairs.sort_unstable();
        pairs.dedup();
        Ok(chunks_for_pairs(self.db.chunks(t), &self.txn, &pairs)?
            .into_iter()
            .map(|(_, v, ids)| (v, ids))
            .collect())
    }

    /// The chunk holding position `key`.
    pub fn chunk_span(&self, t: Table, key: &ChunkKey) -> Result<ChunkSpan> {
        let db = self.db.chunks(t);
        let (k, value) = match db.get_lower_than_or_equal_to(&self.txn, key)? {
            Some((k, v)) => (Some(to_chunk_key(k)?), Some(v.to_vec())),
            None => (None, None),
        };
        let next = match db.get_greater_than(&self.txn, key)? {
            Some((nk, _)) => Some(to_chunk_key(nk)?),
            None => None,
        };
        Ok(ChunkSpan {
            key: k,
            value,
            next,
        })
    }

    pub fn put_chunk(&mut self, t: Table, key: &ChunkKey, value: &[u8]) -> Result<()> {
        self.db.chunks(t).put(&mut self.txn, key, value)?;
        Ok(())
    }

    pub fn delete_chunk(&mut self, t: Table, key: &ChunkKey) -> Result<()> {
        self.db.chunks(t).delete(&mut self.txn, key)?;
        Ok(())
    }

    /// Chunks that may hold elements in the ranges (decode them with
    /// `Pick::Cells`), e.g. to find ways using a moved node.
    pub fn chunks_in_ranges(&self, kind: Kind, ranges: &[CodeRange]) -> Result<Vec<&[u8]>> {
        chunks_in_ranges(self.db.k(kind).data, &self.txn, ranges)
    }

    /// Chunks that hold the given ids, with the ids each holds (sorted).
    pub fn chunks_with_ids(&self, kind: Kind, ids: &[Id]) -> Result<Vec<(&[u8], Vec<Id>)>> {
        let pairs = sorted_pairs(self.cells_of(kind, ids)?);
        Ok(chunks_for_pairs(self.db.k(kind).data, &self.txn, &pairs)?
            .into_iter()
            .map(|(_, v, ids)| (v, ids))
            .collect())
    }

    pub fn put_area_blocks(
        &mut self,
        tile: u32,
        id: u32,
        blocks: &[Vec<(u32, i32)>],
    ) -> Result<()> {
        self.db.area_blocks.put(
            &mut self.txn,
            &area_block_key(tile, id),
            &codec::encode_area_blocks(blocks),
        )?;
        Ok(())
    }

    pub fn delete_area_blocks(&mut self, tile: u32, id: u32) -> Result<()> {
        self.db
            .area_blocks
            .delete(&mut self.txn, &area_block_key(tile, id))?;
        Ok(())
    }

    /// Write pending index changes into the transaction.
    pub fn flush_indexes(&mut self) -> Result<()> {
        self.flush_ids()?;
        self.flush_attic_ids()?;
        self.flush_changes()?;
        self.flush_members()?;
        for ((index, kind, p), changes) in std::mem::take(&mut self.tag_delta) {
            self.flush_tag(self.db.tag_db(kind, index)?, &p, changes)?;
        }
        Ok(())
    }

    fn flush_ids(&mut self) -> Result<()> {
        for ((kind, bucket), changes) in std::mem::take(&mut self.id_delta) {
            let db = self.db.k(kind).ids;
            let key = bucket.to_be_bytes();
            let mut entries: BTreeMap<u16, Cell> = match db.get(&self.txn, &key)? {
                Some(v) => codec::decode_id_bucket(v)
                    .with_context(|| format!("decoding the {kind:?} id bucket {bucket}"))?
                    .into_iter()
                    .collect(),
                None => BTreeMap::new(),
            };
            for (lo, cell) in changes {
                match cell {
                    Some(c) => entries.insert(lo, c),
                    None => entries.remove(&lo),
                };
            }
            self.put_bucket(db, &key, entries, codec::encode_id_bucket)?;
        }
        Ok(())
    }

    fn flush_attic_ids(&mut self) -> Result<()> {
        for ((kind, bucket), changes) in std::mem::take(&mut self.attic_id_delta) {
            let db = self.db.a(kind)?.ids;
            let mut entries = self.stored_attic_ids(db, bucket)?;
            for (k, c) in changes {
                c.apply(&mut entries, k);
            }
            let entries = entries.into_iter().map(|((lo, c), s)| (lo, c, s));
            self.put_bucket(db, &bucket.to_be_bytes(), entries, codec::encode_attic_ids)?;
        }
        Ok(())
    }

    fn flush_changes(&mut self) -> Result<()> {
        let mut hours: BTreeMap<(Kind, Stamp), Vec<(u16, Vec<Id>)>> = BTreeMap::new();
        for ((kind, at), ids) in std::mem::take(&mut self.change_delta) {
            hours
                .entry((kind, at & !codec::CHANGE_SECONDS))
                .or_default()
                .push(((at & codec::CHANGE_SECONDS) as u16, ids));
        }
        for ((kind, hour), new) in hours {
            let db = self.db.a(kind)?.changes;
            let key = hour.to_be_bytes();
            let mut secs: BTreeMap<u16, Vec<Id>> = match db.get(&self.txn, &key)? {
                Some(v) => codec::decode_change_bucket(v)?.into_iter().collect(),
                None => BTreeMap::new(),
            };
            for (sec, ids) in new {
                secs.entry(sec).or_default().extend(ids);
            }
            for ids in secs.values_mut() {
                ids.sort_unstable();
                ids.dedup();
            }
            self.put_bucket(db, &key, secs, codec::encode_change_bucket)?;
        }
        Ok(())
    }

    fn flush_members(&mut self) -> Result<()> {
        for ((index, mtype, bucket), changes) in std::mem::take(&mut self.member_delta) {
            let db = self.db.member_db(index)?;
            let mut set = self.stored_members(db, mtype, bucket)?;
            change_members(&mut set, &changes);
            let key = member_key(ElemType::from_code(mtype), bucket);
            self.put_bucket(db, &key, set, codec::encode_member_bucket)?;
        }
        Ok(())
    }

    /// Store the entries of a bucket, or delete the bucket when it is empty.
    fn put_bucket<T>(
        &mut self,
        db: Database<Bytes, Bytes>,
        key: &[u8],
        entries: impl IntoIterator<Item = T>,
        encode: impl Fn(&[T]) -> Vec<u8>,
    ) -> Result<()> {
        let entries: Vec<T> = entries.into_iter().collect();
        if entries.is_empty() {
            db.delete(&mut self.txn, key)?;
        } else {
            db.put(&mut self.txn, key, &encode(&entries))?;
        }
        Ok(())
    }

    /// Apply the changes of one (key, value) to its index entries.
    fn flush_tag(
        &mut self,
        db: Database<Bytes, Bytes>,
        p: &[u8],
        changes: TagChanges,
    ) -> Result<()> {
        let mut changes = changes.into_iter().peekable();
        while let Some(&(cell, _)) = changes.peek() {
            let probe = [p, &cell.to_bytes()].concat();
            let own = |k: &[u8]| k.starts_with(p) && k.len() == p.len() + 5;
            // Keep the entry key even if its first cell disappears.
            let (stored, mut groups) = match db.get_lower_than_or_equal_to(&self.txn, &probe)? {
                Some((key, value)) if own(key) => {
                    let base = Cell::from_bytes(&key[p.len()..]);
                    let groups = codec::decode_tag_entry(base, value).with_context(|| {
                        format!(
                            "decoding the tag index entry {}",
                            String::from_utf8_lossy(key)
                        )
                    })?;
                    (Some(key.to_vec()), groups.into_iter().collect())
                }
                _ => (None, BTreeMap::new()),
            };
            let next = match db.get_greater_than(&self.txn, &probe)? {
                Some((key, _)) if own(key) => Some(Cell::from_bytes(&key[p.len()..])),
                _ => None,
            };
            while let Some((cell, (add, remove))) =
                changes.next_if(|(cell, _)| next.is_none_or(|end| *cell < end))
            {
                Self::update_tag_cell(&mut groups, cell, add, remove);
            }
            self.write_tag_groups(db, p, stored, groups.into_iter().collect())?;
        }
        Ok(())
    }

    fn update_tag_cell(
        groups: &mut BTreeMap<Cell, Vec<Id>>,
        cell: Cell,
        add: Vec<Id>,
        mut remove: Vec<Id>,
    ) {
        let ids = groups.entry(cell).or_default();
        // An id moved within the cell appears in both lists. Add it back last.
        remove.sort_unstable();
        ids.retain(|id| remove.binary_search(id).is_err());
        ids.extend(add);
        ids.sort_unstable();
        ids.dedup();
        if ids.is_empty() {
            groups.remove(&cell);
        }
    }

    fn write_tag_groups(
        &mut self,
        db: Database<Bytes, Bytes>,
        prefix: &[u8],
        mut stored: Option<Vec<u8>>,
        groups: Vec<(Cell, Vec<Id>)>,
    ) -> Result<()> {
        if groups.is_empty() {
            if let Some(key) = stored {
                db.delete(&mut self.txn, &key)?;
            }
            return Ok(());
        }
        // Split at cell boundaries to keep entries inside a leaf page.
        let mut rest = groups.as_slice();
        while let Some((first, ids)) = rest.first() {
            let mut size = codec::tag_group_size(ids);
            let mut end = 1;
            for (_, ids) in &rest[1..] {
                size += codec::tag_group_size(ids);
                if size > codec::ENTRY_MAX {
                    break;
                }
                end += 1;
            }
            let key = stored
                .take()
                .unwrap_or_else(|| [prefix, &first.to_bytes()].concat());
            let base = Cell::from_bytes(&key[prefix.len()..]);
            db.put(
                &mut self.txn,
                &key,
                &codec::encode_tag_entry(base, &rest[..end]),
            )?;
            rest = &rest[end..];
        }
        Ok(())
    }

    pub fn commit(mut self) -> Result<()> {
        self.flush_indexes()?;
        let n: u64 = self
            .db
            .info
            .get(&self.txn, COMMITS.as_bytes())?
            .and_then(|v| std::str::from_utf8(v).ok()?.parse().ok())
            .unwrap_or(0);
        self.db.info.put(
            &mut self.txn,
            COMMITS.as_bytes(),
            (n + 1).to_string().as_bytes(),
        )?;
        self.txn.commit()?;
        Ok(())
    }

    fn raw(&self, t: Raw) -> Database<Bytes, Bytes> {
        match t {
            Raw::Chunks(t) => self.db.chunks(t),
            Raw::Ids(k) => self.db.k(k).ids,
            Raw::Tags(k) => self.db.k(k).tags,
            Raw::RelMembers => self.db.relmembers,
            Raw::Pending => self.db.pending,
            Raw::AreaBlocks => self.db.area_blocks,
            Raw::Changes(k) => self.db.k(k).attic.expect("attic table").changes,
            Raw::AtticIds(k) => self.db.k(k).attic.expect("attic table").ids,
            Raw::AtticTags(k) => self.db.k(k).attic.expect("attic table").tags,
            Raw::AtticRelMembers => self.db.arelmembers.expect("attic table"),
        }
    }

    /// Append a record after the last key of a table (bulk loads write
    /// every table in key order; pages are filled completely).
    pub fn append(&mut self, t: Raw, key: &[u8], value: &[u8]) -> Result<()> {
        let db = self.raw(t);
        db.put_with_flags(&mut self.txn, heed::PutFlags::APPEND, key, value)
            .with_context(|| format!("appending to {t:?}"))?;
        Ok(())
    }

    /// Remove all records of a table.
    pub fn clear(&mut self, t: Raw) -> Result<()> {
        let db = self.raw(t);
        db.clear(&mut self.txn)?;
        Ok(())
    }

    pub fn delete_info(&mut self, key: &str) -> Result<()> {
        self.db.info.delete(&mut self.txn, key.as_bytes())?;
        Ok(())
    }

    /// Commit and continue in a new transaction (long bulk loads).
    pub fn checkpoint(self) -> Result<WriteTxn<'e>> {
        let db = self.db;
        self.commit()?;
        db.write()
    }
}

/// Decode the meta records of a meta chunk value (all of them).
pub fn decode_meta_chunk(value: &[u8]) -> Result<Vec<MetaRec>> {
    codec::decode_meta(value, Pick::All)
}

/// Apply buffered changes to the entries of a relation member bucket.
fn change_members(set: &mut BTreeSet<(u8, Id)>, changes: &BTreeMap<(u8, Id), bool>) {
    for (e, add) in changes {
        if *add {
            set.insert(*e);
        } else {
            set.remove(e);
        }
    }
}

fn pair_key(a: Id, b: Id) -> [u8; 16] {
    let mut k = [0u8; 16];
    k[..8].copy_from_slice(&a.to_be_bytes());
    k[8..].copy_from_slice(&b.to_be_bytes());
    k
}

fn area_block_key(tile: u32, id: u32) -> [u8; 8] {
    let mut k = [0u8; 8];
    k[..4].copy_from_slice(&tile.to_be_bytes());
    k[4..].copy_from_slice(&id.to_be_bytes());
    k
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        /// Index pages requested ahead (`ReadAhead`).
        pub(super) static REQUESTED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// The window doubles while the pages follow each other, and a jump
    /// ends it.
    #[test]
    fn read_ahead_follows_the_cursor() {
        let mut a = ReadAhead::default();
        let mut requested = |pages: &[usize]| -> Vec<(usize, usize)> {
            pages
                .iter()
                .map(|p| a.turn(*p))
                .filter(|r| !r.is_empty())
                .map(|r| (r.start, r.end))
                .collect()
        };
        assert!(requested(&[100, 200, 150, 90]).is_empty());
        assert_eq!(requested(&[1000, 1001]), [(1002, 1006)]);
        assert!(requested(&[1002]).is_empty());
        assert_eq!(requested(&[1003, 1004, 1006]), [(1006, 1012)]);
        // a gap of more than STEP pages, and a step back
        assert!(requested(&[1011, 1010]).is_empty());
        let long: Vec<usize> = (5000..6000).collect();
        let r = requested(&long);
        assert!(r.windows(2).all(|w| w[0].1 == w[1].0), "{r:?}");
        assert!(
            r.iter().all(|r| r.1 - r.0 <= ReadAhead::WINDOW_MAX),
            "{r:?}"
        );
        assert!(r.len() < 40, "{r:?}");
        assert!((6000..6064).contains(&r[r.len() - 1].1), "{r:?}");
    }

    /// Each walk over many leaves of an index requests pages ahead.
    #[test]
    fn index_walks_read_ahead() {
        let dir = std::env::temp_dir().join(format!("store-ahead-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut osm = String::from("<osm version=\"0.6\">\n");
        for i in 0..8000 {
            osm += &format!(
                "<node id=\"{}\" lat=\"{:.2}\" lon=\"{:.2}\"><tag k=\"kind\" v=\"common\"/><tag k=\"ref\" v=\"{i:030}\"/></node>\n",
                1 + i * 600,
                10.0 + (i / 100) as f64 * 0.1,
                10.0 + (i % 100) as f64 * 0.1,
            );
        }
        let file = dir.join("in.osm");
        std::fs::write(&file, osm + "</osm>\n").unwrap();
        let db = Db::open(&dir.join("db")).unwrap();
        crate::import::import_file(&db, &file, &mut Default::default()).unwrap();
        let snap = db.snapshot().unwrap();
        let everywhere = [CodeRange {
            level: 16,
            lo: 0,
            hi: u32::MAX,
        }];
        let scan = |key: &str, value: Option<&str>, ranges: Option<&[CodeRange]>| {
            let mut n = 0;
            snap.scan_tags(
                Kind::Node,
                Index::Current,
                key,
                value,
                ranges,
                |_, _, ids| {
                    n += ids.len();
                    Ok(Scan::Next)
                },
            )
            .unwrap();
            n
        };
        let ids: Vec<Id> = (0..8000).map(|i| 1 + i * 600).collect();
        // each more than the steps of a cursor after the last
        let apart: Vec<Id> = ids.iter().copied().step_by(5).collect();
        let look_up = |ids: &[Id]| {
            lookup_cells(db.k(Kind::Node).ids, &snap.txn, ids)
                .unwrap()
                .len()
        };
        let walks: [(&str, &dyn Fn() -> usize); 5] = [
            ("a value", &|| scan("kind", Some("common"), None)),
            ("a value in ranges", &|| {
                scan("kind", Some("common"), Some(&everywhere))
            }),
            ("all values", &|| scan("ref", None, None)),
            ("ids", &|| look_up(&ids)),
            ("ids far apart", &|| 5 * look_up(&apart)),
        ];
        for (name, walk) in walks {
            REQUESTED.set(0);
            assert_eq!(walk(), 8000, "{name}");
            assert!(REQUESTED.get() > 10, "{name}: {}", REQUESTED.get());
        }
        drop(snap);
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tag_scan_stops_at_prefix_and_part_bounds() {
        let part = std::sync::Mutex::new(Part {
            hi: b"k\0b\0".to_vec(),
            ..Default::default()
        });
        for ranges in [None, Some(&[][..])] {
            let scan = ValueScan {
                vstart: 2,
                within: b"k\0",
                lo: b"k\0",
                part: Some(&part),
                ranges,
            };
            let mut value = TagValue::default();
            for key in [b"k\0b\x0012345", b"l\0a\x0012345"] {
                let step = scan.entry(key, &mut value, &mut |_| panic!());
                assert!(matches!(step, ValueStep::End(Scan::Next)));
            }
        }
    }

    #[test]
    fn tag_changes_across_entries() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("tag-changes-{}", std::process::id()));
        std::fs::create_dir(&dir)?;
        let db = Db::open(&dir)?;
        let mut txn = db.write()?;
        // Spread the same value over several index entries.
        for i in 1..=2000 {
            txn.tag_add(Kind::Node, "k", "v", Cell::tile(i), i as Id);
        }
        txn.flush_indexes()?;
        // Clear whole entries, then remove and re-add an id in a retained cell.
        for i in 1..=1500 {
            txn.tag_remove(Kind::Node, "k", "v", Cell::tile(i), i as Id);
        }
        let last = Cell::tile(2000);
        txn.tag_remove(Kind::Node, "k", "v", last, 2000);
        txn.tag_add(Kind::Node, "k", "v", last, 2000);
        txn.tag_add(Kind::Node, "k", "v", last, 2000);
        txn.tag_add(Kind::Node, "k", "v", Cell::tile(0), 100);
        txn.commit()?;
        let snap = db.snapshot()?;
        let mut actual = Vec::new();
        snap.scan_tags(
            Kind::Node,
            Index::Current,
            "k",
            Some("v"),
            None,
            |_, cell, ids| {
                actual.push((cell, ids.to_vec()));
                Ok(Scan::Next)
            },
        )?;
        let mut expected = vec![(Cell::tile(0), vec![100])];
        expected.extend((1501..=2000).map(|i| (Cell::tile(i), vec![i as Id])));
        assert_eq!(actual, expected);
        drop(snap);
        drop(db);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn skipping_a_tag_value_resumes_at_the_next_value() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("skip-tag-{}", std::process::id()));
        std::fs::create_dir(&dir)?;
        let db = Db::open(&dir)?;
        let tags = db.k(Kind::Node).tags;
        let mut txn = db.env.write_txn()?;
        // One entry per cell so the scan switches to ranges after VALUE_STEPS.
        for (v, count) in [("a", VALUE_STEPS + 2), ("b", 1)] {
            for i in 1..=count {
                let cell = Cell::tile(i as u32);
                let mut key = tag_prefix("k", v);
                key.extend_from_slice(&cell.to_bytes());
                let data = codec::encode_tag_entry(cell, &[(cell, vec![i as Id])]);
                tags.put(&mut txn, &key, &data)?;
            }
        }
        txn.commit()?;
        let snap = db.snapshot()?;
        let all = [CodeRange {
            level: Cell::tile(0).level,
            lo: 0,
            hi: u32::MAX,
        }];
        for ranges in [None, Some(&all[..])] {
            for skip_at in [VALUE_STEPS, VALUE_STEPS + 1] {
                let mut seen = Vec::new();
                snap.scan_tags_matching(
                    Kind::Node,
                    Index::Current,
                    b"k",
                    None,
                    ranges,
                    |_| Scan::Next,
                    |v, _, ids| {
                        seen.push((v[0], ids[0]));
                        Ok(if seen.len() == skip_at {
                            Scan::SkipValue
                        } else {
                            Scan::Next
                        })
                    },
                )?;
                let mut expected: Vec<_> = (1..=skip_at as Id).map(|id| (b'a', id)).collect();
                expected.push((b'b', 1));
                assert_eq!(seen, expected);
            }
        }
        drop(snap);
        drop(db);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn parent_relations_include_pending_changes() {
        let dir = std::env::temp_dir().join(format!("member-batches-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        {
            let db = Db::open(&dir).unwrap();
            let mut txn = db.write().unwrap();
            txn.relmember_add(ElemType::Node, 254, 1).unwrap();
            txn.relmember_add(ElemType::Node, 255, 2).unwrap();
            txn.relmember_add(ElemType::Node, 256, 3).unwrap();
            txn.relmember_add(ElemType::Node, 257, 4).unwrap();
            txn.relmember_add(ElemType::Way, 255, 5).unwrap();
            txn.flush_indexes().unwrap();
            txn.relmember_remove(ElemType::Node, 255, 2).unwrap();
            txn.relmember_add(ElemType::Node, 255, 6).unwrap();
            let mut rels = BTreeSet::new();
            txn.collect_parent_relations(ElemType::Node, vec![256, 255, 255], &mut rels)
                .unwrap();
            assert_eq!(rels, BTreeSet::from([3, 6]));
            txn.collect_parent_relations(ElemType::Way, vec![255], &mut rels)
                .unwrap();
            assert_eq!(rels, BTreeSet::from([3, 5, 6]));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A flush adds to the stored buckets and deletes those that become empty.
    #[test]
    fn flush_changes_and_deletes_buckets() {
        let dir = std::env::temp_dir().join(format!("flush-buckets-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        {
            let db = Db::open(&dir).unwrap();
            let mut txn = db.write().unwrap();
            let buckets = |txn: &WriteTxn| {
                let attic = db.a(Kind::Node).unwrap();
                [db.k(Kind::Node).ids, attic.ids, db.relmembers].map(|t| t.len(&txn.txn).unwrap())
            };
            let cell = Cell { level: 16, code: 0 };
            let other = Cell { level: 0, code: 0 };
            // the last two ids are in a bucket of their own
            let far = 5 << codec::ID_BUCKET_BITS;
            let ids = [1, 2, far, far + 1];
            for id in ids {
                txn.set_cell(Kind::Node, id, Some(cell));
                txn.attic_cell_add(Kind::Node, id, cell, 100);
                txn.relmember_add(ElemType::Node, id, 7).unwrap();
            }
            txn.flush_indexes().unwrap();
            assert_eq!(buckets(&txn), [2, 2, 2]);

            txn.set_cell(Kind::Node, 1, None);
            txn.set_cell(Kind::Node, 2, Some(other));
            txn.attic_cell_set(Kind::Node, 1, cell, None);
            txn.attic_cell_add(Kind::Node, 2, cell, 90);
            txn.attic_cell_add(Kind::Node, 2, other, 200);
            txn.relmember_remove(ElemType::Node, 1, 7).unwrap();
            for id in [far, far + 1] {
                txn.set_cell(Kind::Node, id, None);
                txn.attic_cell_set(Kind::Node, id, cell, None);
                txn.relmember_remove(ElemType::Node, id, 7).unwrap();
            }
            txn.flush_indexes().unwrap();
            assert_eq!(buckets(&txn), [1, 1, 1]);
            let cells = txn.cells_of(Kind::Node, &ids).unwrap();
            assert_eq!(cells.into_iter().collect::<Vec<_>>(), [(2, other)]);
            let mut attic = txn.attic_cells(Kind::Node, &ids).unwrap();
            assert_eq!(attic.remove(&2), Some(vec![(other, 200), (cell, 100)]));
            assert!(attic.is_empty());
            let parents = ids.map(|id| txn.relations_with_member(ElemType::Node, id).unwrap());
            assert_eq!(parents, [vec![], vec![7], vec![], vec![]]);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The ids of one hour share a bucket, sorted and without duplicates per second.
    #[test]
    fn flush_merges_the_changes_of_an_hour() {
        let dir = std::env::temp_dir().join(format!("flush-hour-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        {
            let db = Db::open(&dir).unwrap();
            let mut txn = db.write().unwrap();
            let hour = 1000 * (codec::CHANGE_SECONDS + 1);
            for changes in [&[(3, 9), (3, 5), (8, 1)][..], &[(3, 7), (3, 5), (5000, 2)]] {
                for (sec, id) in changes {
                    txn.change_add(Kind::Way, hour + sec, *id);
                }
                txn.flush_indexes().unwrap();
            }
            let table = db.a(Kind::Way).unwrap().changes;
            assert_eq!(table.len(&txn.txn).unwrap(), 2);
            let bucket = table.get(&txn.txn, &hour.to_be_bytes()).unwrap().unwrap();
            assert_eq!(
                codec::decode_change_bucket(bucket).unwrap(),
                [(3, vec![5, 7, 9]), (8, vec![1])]
            );
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// `used_by_others` sees another process with the database open, and not
    /// this one. The other process is this test run again with STORE_HOLD set.
    #[test]
    fn used_by_another_process() {
        use std::process::{Command, Stdio};
        if let Some(dir) = std::env::var_os("STORE_HOLD") {
            let dir = Path::new(&dir);
            let _db = Db::open_read(dir, 1, INDEX_THREADS).unwrap();
            std::fs::write(dir.join("held"), "").unwrap();
            // until the parent closes the pipe
            let _ = std::io::stdin().read_line(&mut String::new());
            return;
        }
        let dir = std::env::temp_dir().join(format!("store-held-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let db = Db::open(&dir).unwrap();
        assert!(!db.used_by_others().unwrap());
        let mut other = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "store::tests::used_by_another_process"])
            .env("STORE_HOLD", &dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        for _ in 0..1000 {
            if dir.join("held").exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            dir.join("held").exists(),
            "the other process did not open the database"
        );
        assert!(db.used_by_others().unwrap());
        drop(other.stdin.take());
        assert!(other.wait().unwrap().success());
        assert!(!db.used_by_others().unwrap());
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The chunk lookup as it was before `walk_ranges`: two searches per range.
    fn chunks_in_ranges_plain<'t>(
        db: Database<Bytes, Bytes>,
        txn: &'t RoTxn,
        ranges: &[CodeRange],
    ) -> Vec<&'t [u8]> {
        let mut out = Vec::new();
        let mut last: Option<ChunkKey> = None;
        for r in ranges {
            let lo = chunk_key(
                Cell {
                    level: r.level,
                    code: r.lo,
                },
                0,
            );
            let hi = chunk_key(
                Cell {
                    level: r.level,
                    code: r.hi,
                },
                u64::MAX,
            );
            if last.is_some_and(|l| l >= hi) {
                continue;
            }
            let start = match db.get_lower_than_or_equal_to(txn, &lo).unwrap() {
                Some((k, _)) => to_chunk_key(k).unwrap(),
                None => lo,
            };
            let prev = last;
            let lower = match &prev {
                Some(l) if *l >= start => Bound::Excluded(&l[..]),
                _ => Bound::Included(&start[..]),
            };
            for item in db.range(txn, &(lower, Bound::Included(&hi[..]))).unwrap() {
                let (k, v) = item.unwrap();
                out.push(v);
                last = Some(to_chunk_key(k).unwrap());
            }
        }
        out
    }

    /// Region scans and tag index scans over cell ranges (`walk_ranges`)
    /// give what a search per range gave (chunks) and what a scan of the
    /// whole value gives for the cells in the ranges (tag index), for few
    /// and many ranges, of small and large rectangles, on nodes (one
    /// level) and ways (all levels).
    #[test]
    fn range_walks_match_plain_scans() {
        use crate::geo::Rect;
        let dir = std::env::temp_dir().join(format!("store-walk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        let mut rnd = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        // nodes in clusters over the world, a tag on most; ways of two
        // nodes, short and long (stored at different levels)
        let mut osm = String::from("<osm version=\"0.6\">\n");
        let n = 120_000u64;
        let mut pos = Vec::new();
        let (mut clat, mut clon) = (0.0, 0.0);
        for i in 0..n {
            if i % 400 == 0 {
                (clat, clon) = (
                    -70.0 + rnd(14_000) as f64 / 100.0,
                    -175.0 + rnd(35_000) as f64 / 100.0,
                );
            }
            let (lat, lon) = (
                clat + rnd(2000) as f64 / 10_000.0,
                clon + rnd(2000) as f64 / 10_000.0,
            );
            pos.push((lat, lon));
            let v = match rnd(60) {
                0..20 => "a".to_string(),
                20 => "b".to_string(),
                21..30 => format!("u{}", rnd(5000)),
                _ => String::new(),
            };
            let v = if i % 40_000 == 7 {
                "rare".to_string()
            } else {
                v
            };
            let tag = if v.is_empty() {
                String::new()
            } else {
                format!("<tag k=\"k\" v=\"{v}\"/>")
            };
            osm += &format!(
                "<node id=\"{}\" lat=\"{lat:.5}\" lon=\"{lon:.5}\">{tag}</node>\n",
                i + 1
            );
        }
        for w in 0..30_000u64 {
            let a = rnd(n);
            let b = match rnd(10) {
                0 => rnd(n),
                1..4 => (a + 400 * rnd(30)) % n,
                _ => (a + 1 + rnd(300)) % n,
            };
            let v = ["a", "b", "rare", "c"]
                [[0, 0, 0, 0, 1, 3, 3, 3][rnd(8) as usize] + (w % 9000 == 5) as usize * 2 % 4];
            osm += &format!(
                "<way id=\"{}\"><nd ref=\"{}\"/><nd ref=\"{}\"/><tag k=\"k\" v=\"{v}\"/></way>\n",
                w + 1,
                a + 1,
                b + 1
            );
        }
        let file = dir.join("in.osm");
        std::fs::write(&file, osm + "</osm>\n").unwrap();
        let db = Db::open(&dir.join("db")).unwrap();
        crate::import::import_file(&db, &file, &mut Default::default()).unwrap();
        let snap = db.snapshot().unwrap();
        assert!(snap.chunk_count(Kind::Node).unwrap() >= 40);
        let (mut chunks_seen, mut cells_seen) = (0, 0);
        for (count, size) in [
            (1, 0.01),
            (1, 30.0),
            (3, 0.5),
            (40, 0.02),
            (40, 3.0),
            (500, 0.001),
            (500, 0.3),
            (3000, 0.05),
            (3000, 0.0002),
            (20_000, 0.01),
        ] {
            for round in 0..3 {
                // around nodes (hits) and anywhere (misses)
                let rects: Vec<Rect> = (0..count)
                    .map(|_| {
                        let (lat, lon) = if rnd(4) > 0 || round == 2 {
                            pos[rnd(n) as usize]
                        } else {
                            (
                                -80.0 + rnd(1600) as f64 / 10.0,
                                -179.0 + rnd(3500) as f64 / 10.0,
                            )
                        };
                        let p0 = crate::geo::Pt::from_ll(
                            (lat - size / 2.0).max(-89.0),
                            (lon - size / 2.0).max(-179.9),
                        );
                        let p1 = crate::geo::Pt::from_ll(
                            (lat + size / 2.0).min(89.0),
                            (lon + size / 2.0).min(179.9),
                        );
                        Rect {
                            y0: p0.y,
                            x0: p0.x,
                            y1: p1.y,
                            x1: p1.x,
                        }
                    })
                    .collect();
                for kind in [Kind::Node, Kind::Way] {
                    let ranges = crate::exec::fetch::ranges_for(kind, &rects);
                    let got = chunks_in_ranges(db.k(kind).data, &snap.txn, &ranges).unwrap();
                    let want = chunks_in_ranges_plain(db.k(kind).data, &snap.txn, &ranges);
                    assert_eq!(
                        got.iter().map(|v| v.as_ptr()).collect::<Vec<_>>(),
                        want.iter().map(|v| v.as_ptr()).collect::<Vec<_>>(),
                        "{kind:?} chunks of {count} rectangles of {size}"
                    );
                    chunks_seen += got.len();
                    for value in [
                        Some("a"),
                        Some("b"),
                        Some("rare"),
                        Some("c"),
                        Some("none"),
                        None,
                    ] {
                        let mut got: Vec<(Vec<u8>, Cell, Vec<Id>)> = Vec::new();
                        snap.scan_tags(
                            kind,
                            Index::Current,
                            "k",
                            value,
                            Some(&ranges),
                            |val, cell, ids| {
                                got.push((val.to_vec(), cell, ids.to_vec()));
                                Ok(Scan::Next)
                            },
                        )
                        .unwrap();
                        let mut want: Vec<(Vec<u8>, Cell, Vec<Id>)> = Vec::new();
                        snap.scan_tags(kind, Index::Current, "k", value, None, |val, cell, ids| {
                            if cell_in_ranges(cell, &ranges) {
                                want.push((val.to_vec(), cell, ids.to_vec()));
                            }
                            Ok(Scan::Next)
                        })
                        .unwrap();
                        assert_eq!(
                            got, want,
                            "{kind:?} k={value:?} in {count} rectangles of {size}"
                        );
                        cells_seen += got.len();
                    }
                }
            }
        }
        assert!(
            chunks_seen > 1000 && cells_seen > 10_000,
            "{chunks_seen} chunks, {cells_seen} cells"
        );
        drop(snap);
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `cells_of` finds what a search and a full decode of each bucket
    /// find: ids in neighbouring buckets (cursor steps), far apart (new
    /// searches), in buckets and at ids that do not exist, few (picked on
    /// the calling thread) and many (on the pool).
    #[test]
    fn cells_of_matches_a_plain_lookup() {
        // long sections on the pool
        let _one = crate::exec::tests::pool_test();
        let dir = std::env::temp_dir().join(format!("store-cells-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // node ids in stretches with gaps of whole buckets between them
        let mut ids: Vec<Id> = Vec::new();
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut rnd = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let mut id = 1u64;
        while ids.len() < 400_000 {
            let run = 1 + rnd(3000);
            for _ in 0..run {
                id += 1 + rnd(3) * rnd(2);
                ids.push(id);
            }
            id += rnd(6) * 512 * rnd(2) + rnd(40_000) * (rnd(8) == 0) as u64;
        }
        let mut osm = String::from("<osm version=\"0.6\">\n");
        for (i, id) in ids.iter().enumerate() {
            osm += &format!(
                "<node id=\"{id}\" lat=\"{:.4}\" lon=\"{:.4}\"/>\n",
                -80.0 + (i % 1600) as f64 * 0.1,
                -170.0 + (i / 1600) as f64 * 0.1 + rnd(5) as f64
            );
        }
        let file = dir.join("in.osm");
        std::fs::write(&file, osm + "</osm>\n").unwrap();
        let db = Db::open(&dir.join("db")).unwrap();
        crate::import::import_file(&db, &file, &mut Default::default()).unwrap();
        let snap = db.snapshot().unwrap();
        let plain = |ids: &[Id]| -> Vec<(Id, Cell)> {
            let mut sorted = ids.to_vec();
            sorted.sort_unstable();
            sorted.dedup();
            let mut out = Vec::new();
            for id in sorted {
                if let Some(v) = db
                    .k(Kind::Node)
                    .ids
                    .get(&snap.txn, &(id >> codec::ID_BUCKET_BITS).to_be_bytes())
                    .unwrap()
                {
                    let lo = (id & ((1 << codec::ID_BUCKET_BITS) - 1)) as u16;
                    out.extend(
                        codec::decode_id_bucket(v)
                            .unwrap()
                            .into_iter()
                            .filter(|e| e.0 == lo)
                            .map(|e| (id, e.1)),
                    );
                }
            }
            out
        };
        let last = *ids.last().unwrap();
        let mut found_some = 0;
        for (n, spread) in [
            (1, last),
            (10, last),
            (300, 5000),
            (300, last),
            (5000, 600_000),
            (20_000, last),
            (150_000, last),
            (700_000, last + 3_000_000),
        ] {
            for _ in 0..3 {
                let from = rnd(last);
                let want: Vec<Id> = (0..n).map(|_| from + rnd(spread)).collect();
                let got = snap.cells_of(Kind::Node, &want).unwrap();
                assert_eq!(got, plain(&want), "{n} ids over {spread}");
                found_some += got.len();
            }
        }
        // every id, and every second one
        assert_eq!(snap.cells_of(Kind::Node, &ids).unwrap().len(), ids.len());
        let half: Vec<Id> = ids.iter().step_by(2).copied().collect();
        assert_eq!(snap.cells_of(Kind::Node, &half).unwrap(), plain(&half));
        // the same on several threads, also for fewer ids than threads
        for want in [&ids[..], &half, &half[..3], &[]] {
            assert_eq!(
                snap.look_up_par(want, |s, ids| lookup_cells(
                    s.db.k(Kind::Node).ids,
                    &s.txn,
                    ids
                ))
                .unwrap(),
                plain(want)
            );
        }
        assert!(found_some > 100_000, "{found_some}");
        drop(snap);
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn index_threads_are_shared_and_reused() {
        let dir = std::env::temp_dir().join(format!("store-threads-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        drop(Db::open(&dir.join("db")).unwrap());
        let open = |readers, threads| Db::open_read(&dir.join("db"), readers, threads).unwrap();
        assert!(open(1, 0).snapshot().unwrap().siblings().unwrap().is_none());
        assert_eq!(open(READERS - 2, 5).index_threads, 2);

        let db = open(200, 5);
        let (snap, other) = (db.snapshot().unwrap(), db.snapshot().unwrap());
        let mut threads = std::collections::HashSet::new();
        for (snap, other) in [(&snap, &other), (&other, &snap)].repeat(10) {
            let (snaps, _release) = snap.siblings().unwrap().unwrap();
            assert!(other.siblings().unwrap().is_none(), "all have work");
            // every thread waits until all of them are there
            let (there, start) = (AtomicUsize::new(0), std::time::Instant::now());
            let ids = snap.with_siblings(snaps, |_, _| {
                there.fetch_add(1, SeqCst);
                while there.load(SeqCst) < 6 && start.elapsed().as_secs() < 10 {
                    std::thread::yield_now();
                }
                Ok(vec![std::thread::current().id()])
            });
            threads.extend(ids.unwrap());
        }
        assert_eq!(threads.len(), 6);

        let (snaps, release) = snap.siblings().unwrap().unwrap();
        let failed = snap.with_siblings(snaps, |i, _| {
            assert_ne!(i, 3, "a panic on one thread");
            Ok(vec![i])
        });
        assert_eq!(failed.unwrap_err().to_string(), "index read thread failed");
        drop(release);
        assert_eq!(other.siblings().unwrap().unwrap().0.len(), 5);
        drop((snap, other));
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Review (rv-area): `walk_ranges` against a plain model on small
    /// random tables, with entries at the ends of the ranges, ranges at
    /// every level (level 0, `hi` = u32::MAX), merged ranges and ranges
    /// that overlap (sorted by level and start only, as `is_in` makes
    /// them), with and without `after`, for chunk keys and tag keys (other
    /// values around the one read).
    #[test]
    fn review_walk_ranges_model() {
        let dir = std::env::temp_dir().join(format!("store-rvwalk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("db")).unwrap();
        let mut seed = 0x0DDB_1A5E_5BAD_5EEDu64;
        let mut rnd = move |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n.max(1)
        };
        let (data, tags) = (db.k(Kind::Node).data, db.k(Kind::Node).tags);
        let p: Vec<u8> = b"k\0v\0".to_vec();
        let (mut visits, mut cases) = (0usize, 0usize);
        for round in 0..3000 {
            // ranges: a few levels, codes from a small pool so that they
            // and the entries meet at their ends
            let pool: Vec<u32> = (0..2 + rnd(12))
                .map(|_| match rnd(6) {
                    0 => 0,
                    1 => u32::MAX,
                    2 => u32::MAX - rnd(3) as u32,
                    _ => rnd(1 << 12) as u32 * 4096 + rnd(3) as u32,
                })
                .collect();
            let levels: Vec<u8> = (0..1 + rnd(3))
                .map(|_| {
                    if rnd(5) == 0 {
                        0
                    } else {
                        [3u8, 9, 15, 16][rnd(4) as usize]
                    }
                })
                .collect();
            let mut raw: Vec<CodeRange> = Vec::new();
            for _ in 0..rnd(14) {
                let level = levels[rnd(levels.len() as u64) as usize];
                let (a, b) = (
                    pool[rnd(pool.len() as u64) as usize],
                    pool[rnd(pool.len() as u64) as usize],
                );
                let (lo, hi) = (a.min(b), a.max(b).saturating_add(rnd(3) as u32));
                raw.push(if level == 0 {
                    CodeRange {
                        level,
                        lo: 0,
                        hi: 0,
                    }
                } else {
                    CodeRange { level, lo, hi }
                });
            }
            let ranges = if round % 2 == 0 {
                crate::geo::merge_ranges(raw)
            } else {
                // as `is_in`: sorted by level and start, exact copies removed
                raw.sort_by_key(|r| (r.level, r.lo));
                raw.dedup();
                raw
            };
            // entries: cells at and next to the ends of the ranges and of the pool
            let mut cells: Vec<Cell> = Vec::new();
            for _ in 0..rnd(40) {
                let level = if rnd(4) == 0 {
                    [0u8, 3, 9, 15, 16, 200][rnd(6) as usize]
                } else {
                    levels[rnd(levels.len() as u64) as usize]
                };
                let base = if !ranges.is_empty() && rnd(3) > 0 {
                    let r = ranges[rnd(ranges.len() as u64) as usize];
                    [r.lo, r.hi][rnd(2) as usize]
                } else {
                    pool[rnd(pool.len() as u64) as usize]
                };
                let code = match rnd(3) {
                    0 => base.wrapping_sub(1),
                    1 => base,
                    _ => base.wrapping_add(1),
                };
                cells.push(Cell {
                    level,
                    code: if level == 0 { 0 } else { code },
                });
            }
            let ids = [0u64, 1, 77, u64::MAX - 1, u64::MAX];
            let mut chunk_keys: Vec<Vec<u8>> = cells
                .iter()
                .map(|c| chunk_key(*c, ids[rnd(5) as usize]).to_vec())
                .collect();
            chunk_keys.sort();
            chunk_keys.dedup();
            let mut tag_keys: Vec<Vec<u8>> = cells
                .iter()
                .map(|c| [&p[..], &c.to_bytes()].concat())
                .collect();
            tag_keys.sort();
            tag_keys.dedup();
            {
                let mut w = db.env.write_txn().unwrap();
                data.clear(&mut w).unwrap();
                tags.clear(&mut w).unwrap();
                for k in &chunk_keys {
                    data.put(&mut w, k, k).unwrap();
                }
                for k in &tag_keys {
                    tags.put(&mut w, k, k).unwrap();
                }
                // other values before and after the one read
                for (q, n) in [
                    (&b"k\0u\0"[..], 3),
                    (&b"k\0v\0\x01"[..], 0),
                    (&b"k\0w\0"[..], 3),
                    (&b"k\0"[..], 0),
                ] {
                    for i in 0..n {
                        let k = [
                            q,
                            &Cell {
                                level: 16,
                                code: i * 1000,
                            }
                            .to_bytes(),
                        ]
                        .concat();
                        tags.put(&mut w, &k, &k).unwrap();
                    }
                }
                w.commit().unwrap();
            }
            let txn = db.env.read_txn().unwrap();
            // model: an entry is visited when it is after `after`, at or
            // before the high key of a range, and at or after its low key
            // or the last entry at or before it
            let model = |keys: &[Vec<u8>],
                         lo_of: &dyn Fn(&CodeRange) -> Vec<u8>,
                         hi_of: &dyn Fn(&CodeRange) -> Vec<u8>,
                         after: Option<&[u8]>|
             -> Vec<Vec<u8>> {
                let mut out = Vec::new();
                for (i, k) in keys.iter().enumerate() {
                    if after.is_some_and(|a| k.as_slice() <= a) {
                        continue;
                    }
                    let next = keys.get(i + 1);
                    if ranges.iter().any(|r| {
                        *k <= hi_of(r) && (*k >= lo_of(r) || next.is_none_or(|n| *n > lo_of(r)))
                    }) {
                        out.push(k.clone());
                    }
                }
                out
            };
            // chunks
            let lo_c = |r: &CodeRange| {
                chunk_key(
                    Cell {
                        level: r.level,
                        code: r.lo,
                    },
                    0,
                )
                .to_vec()
            };
            let hi_c = |r: &CodeRange| {
                chunk_key(
                    Cell {
                        level: r.level,
                        code: r.hi,
                    },
                    u64::MAX,
                )
                .to_vec()
            };
            let want = model(&chunk_keys, &lo_c, &hi_c, None);
            let got: Vec<Vec<u8>> = chunks_in_ranges(data, &txn, &ranges)
                .unwrap()
                .into_iter()
                .map(|v| v.to_vec())
                .collect();
            assert_eq!(
                got, want,
                "round {round} chunks, ranges {ranges:?}, keys {chunk_keys:?}"
            );
            if round % 2 == 0 {
                // the function before the patch, where the ranges do not overlap
                let old: Vec<Vec<u8>> = chunks_in_ranges_plain(data, &txn, &ranges)
                    .into_iter()
                    .map(|v| v.to_vec())
                    .collect();
                assert_eq!(got, old, "round {round} chunks (old)");
            }
            visits += got.len();
            // tag entries of the value, with and without `after`
            let lo_t = |r: &CodeRange| {
                [
                    &p[..],
                    &Cell {
                        level: r.level,
                        code: r.lo,
                    }
                    .to_bytes(),
                ]
                .concat()
            };
            let hi_t = |r: &CodeRange| {
                [
                    &p[..],
                    &Cell {
                        level: r.level,
                        code: r.hi,
                    }
                    .to_bytes(),
                ]
                .concat()
            };
            let past = successor(&p);
            let mut afters: Vec<Option<Vec<u8>>> = vec![None];
            afters.extend(tag_keys.iter().take(3).cloned().map(Some));
            if let Some(k) = tag_keys.get(tag_keys.len() / 2) {
                afters.push(Some(k.clone()));
            }
            for after in afters {
                let want = model(&tag_keys, &lo_t, &hi_t, after.as_deref());
                let mut got: Vec<Vec<u8>> = Vec::new();
                let key = |r: &CodeRange, high: bool, k: &mut Vec<u8>| {
                    k.clear();
                    k.extend_from_slice(&p);
                    k.extend_from_slice(
                        &Cell {
                            level: r.level,
                            code: if high { r.hi } else { r.lo },
                        }
                        .to_bytes(),
                    );
                };
                let whole = |k: &[u8]| k.len() == p.len() + 5;
                let done = walk_ranges(
                    tags,
                    &txn,
                    Bound::Excluded(&past[..]),
                    after.as_deref(),
                    &ranges,
                    round % 2 == 0,
                    p.len(),
                    key,
                    |k| k.starts_with(&p) && whole(k),
                    |k, _| {
                        got.push(k.to_vec());
                        Ok(true)
                    },
                )
                .unwrap();
                assert!(done);
                assert_eq!(
                    got, want,
                    "round {round} tags after {after:?}, ranges {ranges:?}, keys {tag_keys:?}"
                );
                visits += got.len();
                cases += 1;
            }
        }
        assert!(
            visits > 10_000 && cases > 3000,
            "{visits} visits, {cases} cases"
        );
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn midpoints_lie_between() {
        let cases: [(&[u8], &[u8]); 7] = [
            (b"key\0", b"key\x01"),
            (b"key\0http://a\0", b"key\0www\0"),
            (b"key\0https://www.a", b"key\0https://www.b"),
            (b"key\0abc\0", b"key\0abc\0\x05"),
            (b"a", b"a\0\0\0\0\0\0\0\0\x01"),
            (b"a\xff\xff\xff\xff\xff\xff\xff\xff", b"b"),
            (b"", b"\x01"),
        ];
        for (a, b) in cases {
            if let Some(m) = midpoint(a, b) {
                assert!(a < m.as_slice() && m.as_slice() < b, "{a:?} {m:?} {b:?}");
                assert!(split_width(a, b).is_some_and(|w| w > 0.0));
            } else {
                assert!(split_width(a, b).is_none());
            }
        }
        assert!(midpoint(b"key\0http://a\0", b"key\0www\0").is_some());
        assert_eq!(midpoint(b"b", b"a"), None);
        assert_eq!(midpoint(b"a", b"a"), None);
        // repeated halving reaches every gap of 2 or more
        let (a, mut b) = (b"key\0abc".to_vec(), b"key\0abd".to_vec());
        for _ in 0..200 {
            match midpoint(&a, &b) {
                Some(m) => b = m,
                None => break,
            }
        }
        assert!(a < b && midpoint(&a, &b).is_none());
        assert_eq!(successor(b"key\0ab"), b"key\0ac");
        assert_eq!(successor(b"key\0a\xff"), b"key\0b");
        assert_eq!(successor(b"key\0"), b"key\x01");
    }
}
